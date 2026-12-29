//! MiTrustService QuickAuth RSA-2048 密钥对持久化存储。
//!
//! 按 `(account_uid, local_device_id, shared_auth_id_B)` 的 SHA-256 摘要作为槽位键，
//! 仅落盘 PKCS#8 PEM 私钥，不记录明文账号或设备标识。

use crate::host::lock_policy::CacheMutex;
use anyhow::{Context, Result};
use rsa::pkcs8::{DecodePrivateKey, EncodePrivateKey, LineEnding};
use rsa::RsaPrivateKey;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const KEY_STORE_FILE: &str = "trust_quickauth_keys.json";

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedKeyMap {
    /// 槽位键（SHA-256 hex）-> PKCS#8 PEM 编码的 RSA-2048 私钥。
    keys: HashMap<String, String>,
}

/// 进程内缓存与磁盘持久化统一的 QuickAuth 密钥仓库。
pub(crate) struct TrustKeyStore {
    cache: CacheMutex<HashMap<(PathBuf, String), RsaPrivateKey>>,
}

impl Default for TrustKeyStore {
    fn default() -> Self {
        Self {
            cache: CacheMutex::new_default("QuickAuth 私钥缓存"),
        }
    }
}

impl TrustKeyStore {
    /// 按账号、本机设备标识与对端 `shared_auth_id_B` 派生不可逆槽位键。
    fn slot_key(account_uid: &str, local_device_id: &str, shared_auth_id_b: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(account_uid.as_bytes());
        hasher.update(b"\0");
        hasher.update(local_device_id.as_bytes());
        hasher.update(b"\0");
        hasher.update(shared_auth_id_b.trim().to_ascii_lowercase().as_bytes());
        hex::encode(hasher.finalize())
    }

    fn store_path(data_dir: &Path) -> PathBuf {
        data_dir.join(KEY_STORE_FILE)
    }

    /// 读取已持久化的 RSA-2048 私钥；不存在或损坏时返回 `None`。
    pub(crate) fn get(
        &self,
        data_dir: &Path,
        account_uid: &str,
        local_device_id: &str,
        shared_auth_id_b: &str,
    ) -> Option<RsaPrivateKey> {
        let slot = Self::slot_key(account_uid, local_device_id, shared_auth_id_b);
        let path = Self::store_path(data_dir);
        if let Some(key) = self.cache.lock().get(&(path.clone(), slot.clone())) {
            return Some(key.clone());
        }
        let raw = std::fs::read_to_string(&path).ok()?;
        let persisted: PersistedKeyMap = serde_json::from_str(&raw).ok()?;
        let pem = persisted.keys.get(&slot)?;
        let private = RsaPrivateKey::from_pkcs8_pem(pem).ok()?;
        self.cache.lock().insert((path, slot), private.clone());
        Some(private)
    }

    /// 生成新的 RSA-2048 密钥对并原子写入磁盘，覆盖该槽位旧密钥。
    pub(crate) fn generate_and_store(
        &self,
        data_dir: &Path,
        account_uid: &str,
        local_device_id: &str,
        shared_auth_id_b: &str,
    ) -> Result<RsaPrivateKey> {
        let private = RsaPrivateKey::new(&mut rand::rng(), 2048)
            .context("生成 QuickAuth RSA-2048 密钥对失败")?;
        let pem = private
            .to_pkcs8_pem(LineEnding::LF)
            .context("编码 QuickAuth RSA 私钥失败")?
            .to_string();
        let slot = Self::slot_key(account_uid, local_device_id, shared_auth_id_b);
        let path = Self::store_path(data_dir);

        let mut cache = self.cache.lock();
        let mut persisted = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<PersistedKeyMap>(&raw).ok())
            .unwrap_or_default();
        persisted.keys.insert(slot.clone(), pem);
        write_persisted_atomic(&path, &persisted)?;
        cache.insert((path, slot), private.clone());
        Ok(private)
    }

    /// 切换账号或登出时清空进程内密钥缓存。
    pub(crate) fn clear_cache(&self) {
        self.cache.lock().clear();
    }
}

fn write_persisted_atomic(path: &Path, data: &PersistedKeyMap) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(data).context("序列化 QuickAuth 密钥表失败")?;
    crate::host::atomic_file::write(path, &bytes).context("原子写入 QuickAuth 密钥文件失败")
}
