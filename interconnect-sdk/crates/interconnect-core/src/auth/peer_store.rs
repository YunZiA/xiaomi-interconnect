//! 按账号隔离的证书认证对端记录。
//!
//! 仅当证书背书的 `AccountPair` 握手返回 [`VerifiedXiaomiPeer`] 后才准许写入凭据。
//! 本存储按单个小米账号 UID 隔离且仅保存公钥，绝不写入设备私钥、会话密钥、Passport
//! 令牌或剪贴板内容。

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::trusted_auth::TrustedPeerCredential;
use crate::identity::{cert_enrol::DeviceIdentity, x509::VerifiedXiaomiPeer};

const STORE_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustUpdate {
    Inserted,
    Unchanged,
    Rotated,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TrustedPeerStoreFile {
    version: u32,
    account_uid: String,
    peers: BTreeMap<String, TrustedPeerCredential>,
}

/// 按账号隔离、原子持久化的小米可信对端存储。
///
/// 本类型刻意不实现 `Debug`。尽管文件仅含公钥，但将完整信任图视作私密数据可避免
/// 通过诊断输出泄露稳定的账号或设备标识。
pub struct TrustedPeerStore {
    path: PathBuf,
    local_did: String,
    file: TrustedPeerStoreFile,
    /// 内存中预计算的公钥 SHA-256 指纹缓存，避免 D2D 匹配时重复做 P-256 曲线校验。
    fingerprints: BTreeMap<String, [u8; 32]>,
}

impl TrustedPeerStore {
    /// 加载绑定至 `identity` 的存储；若文件不存在则返回空的内存存储，待首次信任更新成功时落盘。
    pub fn load(path: impl Into<PathBuf>, identity: &DeviceIdentity) -> anyhow::Result<Self> {
        let path = path.into();
        let (file, migrated) = match std::fs::read(&path) {
            Ok(bytes) => {
                let mut file: TrustedPeerStoreFile =
                    serde_json::from_slice(&bytes).context("decode Xiaomi trusted-peer store")?;
                let migrated = migrate_file(&mut file, identity)?;
                validate_file(&file, identity)?;
                (file, migrated)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (
                TrustedPeerStoreFile {
                    version: STORE_VERSION,
                    account_uid: identity.uid.clone(),
                    peers: BTreeMap::new(),
                },
                false,
            ),
            Err(error) => return Err(error).context("read Xiaomi trusted-peer store"),
        };
        let mut fingerprints = BTreeMap::new();
        for (did, credential) in &file.peers {
            fingerprints.insert(did.clone(), public_key_sha256(&credential.public_key_bytes()?));
        }
        let store = Self {
            path,
            local_did: identity.did.clone(),
            file,
            fingerprints,
        };
        if migrated {
            store
                .persist()
                .context("persist migrated Xiaomi trusted-peer store")?;
        }
        Ok(store)
    }

    #[cfg(target_os = "linux")]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[cfg(target_os = "linux")]
    pub fn account_uid(&self) -> &str {
        &self.file.account_uid
    }

    pub fn len(&self) -> usize {
        self.file.peers.len()
    }

    #[cfg(target_os = "linux")]
    pub fn is_empty(&self) -> bool {
        self.file.peers.is_empty()
    }

    pub fn get(&self, did: &str) -> Option<&TrustedPeerCredential> {
        self.file.peers.get(did)
    }

    /// 返回加载或写入时预计算的对端公钥 SHA-256 指纹。
    pub(crate) fn public_key_fingerprint(&self, did: &str) -> Option<[u8; 32]> {
        self.fingerprints.get(did).copied()
    }

    /// 校验对端是否仍在当前可信集合中，优先复用预计算公钥指纹避免重复解析 P-256 公钥。
    pub(crate) fn contains_verified_peer(&self, peer: &VerifiedXiaomiPeer) -> bool {
        let peer_public_key_sha256 = public_key_sha256(&peer.public_key);
        self.contains_verified_peer_with_fingerprint(peer, &peer_public_key_sha256)
    }

    /// 使用调用方预计算的公钥 SHA-256 指纹校验对端是否仍在当前可信集合中。
    ///
    /// 完整比对 `uid`、`did`、`device_type`、`ability` 与公钥指纹；仅当内存指纹缓存意外缺失时
    /// 回退到解析凭据公钥字节的原路径。
    pub(crate) fn contains_verified_peer_with_fingerprint(
        &self,
        peer: &VerifiedXiaomiPeer,
        peer_public_key_sha256: &[u8; 32],
    ) -> bool {
        let Some(credential) = self.file.peers.get(&peer.subject.did) else {
            return false;
        };
        if credential.uid != peer.subject.uid
            || credential.did != peer.subject.did
            || credential.device_type != peer.subject.device_type
            || credential.ability != peer.subject.ability
        {
            return false;
        }
        match self.fingerprints.get(&peer.subject.did) {
            Some(cached) => cached == peer_public_key_sha256,
            None => credential
                .public_key_bytes()
                .is_ok_and(|key| key == peer.public_key),
        }
    }

    pub fn credentials(&self) -> impl Iterator<Item = &TrustedPeerCredential> {
        self.file.peers.values()
    }

    /// 持久化新通过证书认证的对端。
    ///
    /// 同一 DID 变更公钥时仅允许通过本方法更新（因其输入来自成功的 `AccountPair`），
    /// 作为显式的密钥轮换路径；调用方绝不得用发现元数据构造凭据并写入此处。
    pub fn record_account_pair(
        &mut self,
        peer: &VerifiedXiaomiPeer,
    ) -> anyhow::Result<TrustUpdate> {
        if !peer.subject.matches_account(&self.file.account_uid) {
            bail!("verified Xiaomi peer belongs to a different account");
        }
        if peer.subject.did == self.local_did {
            bail!("refusing to trust the local Xiaomi device as a remote peer");
        }
        let credential = TrustedPeerCredential::from_verified(peer);
        validate_credential(&credential, &self.file.account_uid)?;

        let update = match self.file.peers.get(&credential.did) {
            None => TrustUpdate::Inserted,
            Some(current) if current == &credential => TrustUpdate::Unchanged,
            Some(current)
                if current.uid == credential.uid
                    && current.did == credential.did
                    && current.device_type == credential.device_type =>
            {
                TrustUpdate::Rotated
            }
            Some(_) => bail!("verified Xiaomi peer conflicts with the stored device identity"),
        };

        if update != TrustUpdate::Unchanged {
            let fingerprint = public_key_sha256(&peer.public_key);
            let did = credential.did.clone();
            self.file.peers.insert(did.clone(), credential);
            self.fingerprints.insert(did, fingerprint);
            if let Err(error) = self.persist() {
                // 下次进程启动时重新加载，比声称未持久落盘的信任更新已生效更安全；
                // 保留内存值并向调用方暴露持久化失败错误。
                return Err(error);
            }
        }
        Ok(update)
    }

    #[cfg(target_os = "linux")]
    pub fn remove(&mut self, did: &str) -> anyhow::Result<bool> {
        let removed = self.file.peers.remove(did).is_some();
        if removed {
            self.fingerprints.remove(did);
            self.persist()?;
        }
        Ok(removed)
    }

    pub fn persist(&self) -> anyhow::Result<()> {
        validate_file_for_uid(&self.file, &self.file.account_uid)?;
        if let Some(parent) = self.path.parent() {
            create_private_directory(parent)?;
        }
        crate::util::atomic_file::write(&self.path, &serde_json::to_vec_pretty(&self.file)?)
            .context("commit Xiaomi trusted-peer store")?;
        Ok(())
    }
}

fn migrate_file(
    file: &mut TrustedPeerStoreFile,
    identity: &DeviceIdentity,
) -> anyhow::Result<bool> {
    if file.version != STORE_VERSION {
        bail!(
            "unsupported Xiaomi trusted-peer store version {}",
            file.version
        );
    }
    if file.account_uid != identity.uid {
        bail!("Xiaomi trusted-peer store belongs to a different account");
    }

    let mut migrated = false;
    if file.peers.remove(&identity.did).is_some() {
        tracing::warn!("检测到可信设备存储包含本机身份记录，已自动清理");
        migrated = true;
    }
    for (did, credential) in &mut file.peers {
        if did != &credential.did {
            bail!("Xiaomi trusted-peer store has a mismatched device key");
        }
        migrated |= credential.migrate_legacy_account_uid(&file.account_uid)?;
    }
    Ok(migrated)
}

fn validate_file(file: &TrustedPeerStoreFile, identity: &DeviceIdentity) -> anyhow::Result<()> {
    validate_file_for_uid(file, &identity.uid)
}

fn validate_file_for_uid(file: &TrustedPeerStoreFile, uid: &str) -> anyhow::Result<()> {
    if file.version != STORE_VERSION {
        bail!(
            "unsupported Xiaomi trusted-peer store version {}",
            file.version
        );
    }
    if file.account_uid != uid {
        bail!("Xiaomi trusted-peer store belongs to a different account");
    }
    for (did, credential) in &file.peers {
        if did != &credential.did {
            bail!("Xiaomi trusted-peer store has a mismatched device key");
        }
        validate_credential(credential, uid)?;
    }
    Ok(())
}

fn validate_credential(credential: &TrustedPeerCredential, uid: &str) -> anyhow::Result<()> {
    if !credential.subject()?.matches_account(uid) {
        bail!("trusted Xiaomi peer belongs to a different account");
    }
    let _ = credential.public_key_bytes()?;
    Ok(())
}

fn public_key_sha256(public_key: &[u8]) -> [u8; 32] {
    Sha256::digest(public_key).into()
}

fn create_private_directory(path: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(path).context("create Xiaomi trusted-peer directory")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .context("protect Xiaomi trusted-peer directory")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{cert_enrol::local_test_identity::TestAuthority, x509::verify_xiaomi_leaf_at};

    #[test]
    fn trusted_peer_store_rejects_local_device_and_prunes_legacy_self_entry() {
        let authority = TestAuthority::new();
        let (_, local) = authority.identity("fixture-account");
        let (_, remote) = authority.identity("fixture-account");
        let verified = |id: &DeviceIdentity| {
            verify_xiaomi_leaf_at(
                &id.leaf_certificate_der().unwrap(),
                &id.level2_certificate_der().unwrap(),
                crate::util::clock::unix_seconds(),
            )
            .unwrap()
        };
        let local_peer = verified(&local);
        let remote_peer = verified(&remote);
        let dir = std::env::temp_dir().join(format!("trusted-peer-self-{}", uuid::Uuid::new_v4()));
        let path = dir.join("trusted-peers.json");

        let mut store = TrustedPeerStore::load(&path, &local).unwrap();
        assert!(store.record_account_pair(&local_peer).is_err());
        assert_eq!(store.len(), 0);
        store.record_account_pair(&remote_peer).unwrap();
        assert_eq!(
            store.public_key_fingerprint(&remote.did),
            Some(public_key_sha256(&remote_peer.public_key))
        );

        // 模拟历史版本写入的本机自连脏记录，重新加载时必须自动裁剪并落盘。
        let mut raw: TrustedPeerStoreFile =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        raw.peers.insert(
            local.did.clone(),
            TrustedPeerCredential::from_verified(&local_peer),
        );
        crate::util::atomic_file::write(&path, &serde_json::to_vec_pretty(&raw).unwrap()).unwrap();

        let healed = TrustedPeerStore::load(&path, &local).unwrap();
        assert!(healed.get(&local.did).is_none());
        assert!(healed.get(&remote.did).is_some());
        let on_disk: TrustedPeerStoreFile =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(!on_disk.peers.contains_key(&local.did));
        assert!(on_disk.peers.contains_key(&remote.did));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn contains_verified_peer_with_fingerprint_skips_reparsing_and_rejects_mismatches() {
        let authority = TestAuthority::new();
        let (_, local) = authority.identity("fixture-account");
        let (_, remote) = authority.identity("fixture-account");
        let (_, replacement_key_holder) = authority.identity("fixture-account");
        let verified = |id: &DeviceIdentity| {
            verify_xiaomi_leaf_at(
                &id.leaf_certificate_der().unwrap(),
                &id.level2_certificate_der().unwrap(),
                crate::util::clock::unix_seconds(),
            )
            .unwrap()
        };
        let remote_peer = verified(&remote);
        let replacement_peer_key = verified(&replacement_key_holder).public_key;
        let dir = std::env::temp_dir().join(format!(
            "trusted-peer-fingerprint-{}",
            uuid::Uuid::new_v4()
        ));
        let path = dir.join("trusted-peers.json");

        let mut store = TrustedPeerStore::load(&path, &local).unwrap();
        assert_eq!(
            store.record_account_pair(&remote_peer).unwrap(),
            TrustUpdate::Inserted
        );

        let fingerprint = public_key_sha256(&remote_peer.public_key);
        let parses_before = crate::auth::trusted_auth::public_key_parse_calls();
        for _ in 0..1_000 {
            assert!(store.contains_verified_peer_with_fingerprint(&remote_peer, &fingerprint));
        }
        assert_eq!(
            crate::auth::trusted_auth::public_key_parse_calls() - parses_before,
            0,
            "稳定会话重复校验 1,000 次时公钥解析增量必须为 0"
        );

        // 字段不符或指纹不符均必须拒绝。
        let mut wrong_device_type = remote_peer.clone();
        wrong_device_type.subject.device_type += 1;
        assert!(!store.contains_verified_peer_with_fingerprint(&wrong_device_type, &fingerprint));

        let mut wrong_ability = remote_peer.clone();
        wrong_ability.subject.ability = Some(wrong_ability.subject.ability.unwrap_or(0) + 1);
        assert!(!store.contains_verified_peer_with_fingerprint(&wrong_ability, &fingerprint));

        let mut wrong_uid = remote_peer.clone();
        wrong_uid.subject.uid = "fixture-wrong-pairwise-uid".to_owned();
        assert!(!store.contains_verified_peer_with_fingerprint(&wrong_uid, &fingerprint));

        let wrong_fingerprint = [0x5Au8; 32];
        assert!(!store.contains_verified_peer_with_fingerprint(&remote_peer, &wrong_fingerprint));

        // 缓存指纹意外缺失时回退原解析路径并维持语义一致。
        store.fingerprints.remove(&remote_peer.subject.did);
        let fallback_before = crate::auth::trusted_auth::public_key_parse_calls();
        assert!(store.contains_verified_peer_with_fingerprint(&remote_peer, &fingerprint));
        assert_eq!(
            crate::auth::trusted_auth::public_key_parse_calls() - fallback_before,
            1
        );

        // 凭据轮换（同 DID 换新公钥）后，旧凭据与旧指纹必须被拒绝，新凭据通过。
        let mut rotated_peer = remote_peer.clone();
        rotated_peer.public_key = replacement_peer_key;
        let rotated_fingerprint = public_key_sha256(&rotated_peer.public_key);
        assert_eq!(
            store.record_account_pair(&rotated_peer).unwrap(),
            TrustUpdate::Rotated
        );
        assert!(!store.contains_verified_peer_with_fingerprint(&remote_peer, &fingerprint));
        assert!(store.contains_verified_peer_with_fingerprint(&rotated_peer, &rotated_fingerprint));

        let _ = std::fs::remove_dir_all(dir);
    }
}
