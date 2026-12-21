//! Persistent same-account Xiaomi trusted-device credentials.
//!
//! A credential is admitted only after the certificate-backed `AccountPair`
//! handshake has returned a [`VerifiedXiaomiPeer`].  The store is scoped to one
//! Xiaomi account UID and contains public keys only; device private keys,
//! session keys, passport tokens and clipboard contents are never written here.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};

use crate::continuity::identity::{cert_enrol::DeviceIdentity, x509::VerifiedXiaomiPeer};
use super::trusted_auth::TrustedPeerCredential;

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

/// Account-scoped, atomically persisted Xiaomi trusted-peer store.
///
/// This type intentionally has no `Debug` implementation. Although the file
/// contains public keys only, treating the complete trust graph as private
/// avoids leaking stable account/device identifiers through diagnostics.
pub struct TrustedPeerStore {
    path: PathBuf,
    file: TrustedPeerStoreFile,
}

impl TrustedPeerStore {
    /// Load the store bound to `identity`, or create an empty in-memory store
    /// when the file does not exist. The first successful trust update writes
    /// it to disk.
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
        let store = Self { path, file };
        if migrated {
            store
                .persist()
                .context("persist migrated Xiaomi trusted-peer store")?;
        }
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn account_uid(&self) -> &str {
        &self.file.account_uid
    }

    pub fn len(&self) -> usize {
        self.file.peers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.file.peers.is_empty()
    }

    pub fn get(&self, did: &str) -> Option<&TrustedPeerCredential> {
        self.file.peers.get(did)
    }

    pub fn credentials(&self) -> impl Iterator<Item = &TrustedPeerCredential> {
        self.file.peers.values()
    }

    /// Persist a freshly certificate-authenticated peer.
    ///
    /// A changed public key for the same DID is accepted only through this
    /// method, because its input is the output of a successful `AccountPair`.
    /// This is the explicit key-rotation path; callers must never construct a
    /// credential from discovery metadata and insert it here.
    pub fn record_account_pair(
        &mut self,
        peer: &VerifiedXiaomiPeer,
    ) -> anyhow::Result<TrustUpdate> {
        if !peer.subject.matches_account(&self.file.account_uid) {
            bail!("verified Xiaomi peer belongs to a different account");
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
            self.file.peers.insert(credential.did.clone(), credential);
            if let Err(error) = self.persist() {
                // Reloading on the next process start is safer than claiming a
                // trust update that was not durably committed. Keep the
                // in-memory value but surface the failure to the caller.
                return Err(error);
            }
        }
        Ok(update)
    }

    pub fn remove(&mut self, did: &str) -> anyhow::Result<bool> {
        let removed = self.file.peers.remove(did).is_some();
        if removed {
            self.persist()?;
        }
        Ok(removed)
    }

    pub fn persist(&self) -> anyhow::Result<()> {
        validate_file_for_uid(&self.file, &self.file.account_uid)?;
        if let Some(parent) = self.path.parent() {
            create_private_directory(parent)?;
        }
        let file_name = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("xiaomi-trusted-peers");
        let temporary = self
            .path
            .with_file_name(format!(".{file_name}.{}.tmp", uuid::Uuid::new_v4()));
        std::fs::write(&temporary, serde_json::to_vec_pretty(&self.file)?)
            .context("write Xiaomi trusted-peer store")?;
        protect_private_file(&temporary)?;
        if let Err(error) = std::fs::rename(&temporary, &self.path) {
            let _ = std::fs::remove_file(&temporary);
            return Err(error).context("commit Xiaomi trusted-peer store");
        }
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

fn protect_private_file(path: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .context("protect Xiaomi trusted-peer store")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::continuity::identity::x509::XiaomiCertificateSubject;
    use p256::{ecdsa::SigningKey, SecretKey};

    fn scalar(value: u8) -> [u8; 32] {
        let mut bytes = [0u8; 32];
        bytes[31] = value;
        bytes
    }

    fn identity(uid: &str, did: &str, value: u8) -> DeviceIdentity {
        let signing = SigningKey::from(SecretKey::from_slice(&scalar(value)).unwrap());
        DeviceIdentity {
            private_key_hex: hex::encode(signing.to_bytes()),
            public_key_hex: hex::encode(signing.verifying_key().to_encoded_point(false).as_bytes()),
            subject_cn: XiaomiCertificateSubject::for_account(uid, did, 4)
                .unwrap()
                .common_name(),
            level2_cert_pem: None,
            level3_cert_pem: None,
            uid: uid.into(),
            did: did.into(),
            device_type: 4,
        }
    }

    fn peer(uid: &str, did: &str, value: u8) -> VerifiedXiaomiPeer {
        let signing = SigningKey::from(SecretKey::from_slice(&scalar(value)).unwrap());
        VerifiedXiaomiPeer {
            subject: XiaomiCertificateSubject::for_account(uid, did, 4).unwrap(),
            public_key: signing
                .verifying_key()
                .to_encoded_point(false)
                .as_bytes()
                .try_into()
                .unwrap(),
        }
    }

    #[test]
    fn persists_multiple_account_scoped_peers_privately() {
        let root = std::env::temp_dir().join(format!("xiaomi-trust-{}", uuid::Uuid::new_v4()));
        let path = root.join("trusted-peers.json");
        let local = identity("same_user", "linux", 1);
        let mut store = TrustedPeerStore::load(&path, &local).unwrap();
        assert_eq!(
            store
                .record_account_pair(&peer("same_user", "phone", 2))
                .unwrap(),
            TrustUpdate::Inserted
        );
        assert_eq!(
            store
                .record_account_pair(&peer("same_user", "tablet", 3))
                .unwrap(),
            TrustUpdate::Inserted
        );
        assert_eq!(store.len(), 2);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }

        let loaded = TrustedPeerStore::load(&path, &local).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded.get("phone").unwrap().did, "phone");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rotates_a_key_only_from_verified_account_pair_output() {
        let root = std::env::temp_dir().join(format!("xiaomi-rotate-{}", uuid::Uuid::new_v4()));
        let path = root.join("trusted-peers.json");
        let local = identity("same_user", "linux", 1);
        let mut store = TrustedPeerStore::load(&path, &local).unwrap();
        assert_eq!(
            store
                .record_account_pair(&peer("same_user", "phone", 2))
                .unwrap(),
            TrustUpdate::Inserted
        );
        assert_eq!(
            store
                .record_account_pair(&peer("same_user", "phone", 2))
                .unwrap(),
            TrustUpdate::Unchanged
        );
        let old = store.get("phone").unwrap().public_key_bytes().unwrap();
        assert_eq!(
            store
                .record_account_pair(&peer("same_user", "phone", 4))
                .unwrap(),
            TrustUpdate::Rotated
        );
        assert_ne!(store.get("phone").unwrap().public_key_bytes().unwrap(), old);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_cross_account_and_corrupt_index_entries() {
        let root = std::env::temp_dir().join(format!("xiaomi-invalid-{}", uuid::Uuid::new_v4()));
        let path = root.join("trusted-peers.json");
        let local = identity("same_user", "linux", 1);
        let mut store = TrustedPeerStore::load(&path, &local).unwrap();
        assert!(store
            .record_account_pair(&peer("other_user", "phone", 2))
            .is_err());

        std::fs::create_dir_all(&root).unwrap();
        let credential = TrustedPeerCredential::from_verified(&peer("same_user", "phone", 2));
        let corrupt = serde_json::json!({
            "version": STORE_VERSION,
            "account_uid": "same_user",
            "peers": { "wrong-index": credential }
        });
        std::fs::write(&path, serde_json::to_vec(&corrupt).unwrap()).unwrap();
        assert!(TrustedPeerStore::load(&path, &local).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_store_from_another_account() {
        let root = std::env::temp_dir().join(format!("xiaomi-account-{}", uuid::Uuid::new_v4()));
        let path = root.join("trusted-peers.json");
        let first = identity("first_user", "linux", 1);
        let second = identity("second_user", "linux", 2);
        let mut store = TrustedPeerStore::load(&path, &first).unwrap();
        store
            .record_account_pair(&peer("first_user", "phone", 3))
            .unwrap();
        assert!(TrustedPeerStore::load(&path, &second).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
