//! Private, account-scoped storage for Xiaomi MessageCenter advertising keys.
//!
//! Every participating device owns one random 32-byte local `adv_key`. Trusted
//! peers learn it through the protected SyncFrame exchange and retain it to
//! decrypt that device's MessageCenter advertisements. These keys are unrelated
//! to the Auth/AccountPair session key and are never derived from UID/DID data.

use std::{
    collections::BTreeMap,
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{bail, Context};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};

use crate::continuity::{
    identity::{
        cert_enrol::DeviceIdentity,
        x509::{VerifiedXiaomiPeer, XiaomiCertificateSubject},
    },
    wire::sync_frame::ADV_KEY_LEN,
};

const STORE_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdvKeyUpdate {
    Inserted,
    Unchanged,
    Rotated,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredRemoteAdvKey {
    uid: String,
    did: String,
    device_type: u32,
    #[serde(default)]
    ability: Option<u32>,
    key_base64: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AdvKeyStoreFile {
    version: u32,
    account_uid: String,
    local_did: String,
    local_key_base64: String,
    /// Stored as a list so duplicate DIDs remain observable and rejectable.
    remote_keys: Vec<StoredRemoteAdvKey>,
}

#[derive(Clone, PartialEq, Eq)]
struct RemoteAdvKey {
    uid: String,
    did: String,
    device_type: u32,
    ability: Option<u32>,
    key: [u8; ADV_KEY_LEN],
}

#[derive(Clone)]
struct AdvKeyState {
    account_uid: String,
    local_did: String,
    local_key: [u8; ADV_KEY_LEN],
    remote_keys: BTreeMap<String, RemoteAdvKey>,
}

/// Durable Xiaomi advertising-key state.
///
/// This type and its internal records intentionally omit `Debug`: account IDs,
/// the trust graph, and key bytes must not be emitted through diagnostics.
pub struct AdvKeyStore {
    path: PathBuf,
    state: AdvKeyState,
}

impl AdvKeyStore {
    /// Load an account/device-bound store, or create and immediately persist a
    /// cryptographically random local key when no store exists.
    pub fn load_or_create(
        path: impl Into<PathBuf>,
        identity: &DeviceIdentity,
    ) -> anyhow::Result<Self> {
        validate_identity(identity)?;
        let path = path.into();
        reject_non_regular_file(&path)?;

        let (state, migrated) = match std::fs::read(&path) {
            Ok(bytes) => {
                let file: AdvKeyStoreFile =
                    serde_json::from_slice(&bytes).context("decode Xiaomi adv-key store")?;
                state_from_file(file, identity)?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (
                AdvKeyState {
                    account_uid: identity.uid.clone(),
                    local_did: identity.certificate_subject()?.did,
                    local_key: generate_key(),
                    remote_keys: BTreeMap::new(),
                },
                true,
            ),
            Err(error) => return Err(error).context("read Xiaomi adv-key store"),
        };

        let store = Self { path, state };
        if migrated || !store.path.exists() {
            persist_state(&store.path, &store.state)?;
        } else {
            protect_private_file(&store.path)?;
        }
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn account_uid(&self) -> &str {
        &self.state.account_uid
    }

    pub fn local_did(&self) -> &str {
        &self.state.local_did
    }

    pub fn local_key(&self) -> &[u8; ADV_KEY_LEN] {
        &self.state.local_key
    }

    pub fn remote_key(&self, did: &str) -> Option<&[u8; ADV_KEY_LEN]> {
        self.state.remote_keys.get(did).map(|entry| &entry.key)
    }

    pub fn remote_keys(&self) -> Vec<(String, [u8; ADV_KEY_LEN])> {
        self.state
            .remote_keys
            .iter()
            .map(|(did, entry)| (did.clone(), entry.key))
            .collect()
    }

    pub fn remote_device_type(&self, did: &str) -> Option<u32> {
        self.state
            .remote_keys
            .get(did)
            .map(|entry| entry.device_type)
    }

    pub fn remote_len(&self) -> usize {
        self.state.remote_keys.len()
    }

    /// Generate and durably commit a fresh local advertising key. The old key
    /// remains active in memory if persistence fails.
    pub fn rotate_local(&mut self) -> anyhow::Result<[u8; ADV_KEY_LEN]> {
        let mut next = self.state.clone();
        next.local_key = generate_key();
        persist_state(&self.path, &next)?;
        self.state = next;
        Ok(self.state.local_key)
    }

    /// Save a remote key received through a completed, authenticated Xiaomi
    /// channel. Discovery metadata or unauthenticated network input must never
    /// be passed to this method.
    pub fn record_authenticated_remote(
        &mut self,
        peer: &VerifiedXiaomiPeer,
        key: [u8; ADV_KEY_LEN],
    ) -> anyhow::Result<AdvKeyUpdate> {
        validate_verified_peer(peer, &self.state)?;
        let next_entry = RemoteAdvKey {
            uid: peer.subject.uid.clone(),
            did: peer.subject.did.clone(),
            device_type: peer.subject.device_type,
            ability: peer.subject.ability,
            key,
        };

        let update = match self.state.remote_keys.get(&next_entry.did) {
            None => AdvKeyUpdate::Inserted,
            Some(current) if current == &next_entry => AdvKeyUpdate::Unchanged,
            Some(current)
                if current.uid == next_entry.uid
                    && current.did == next_entry.did
                    && current.device_type == next_entry.device_type =>
            {
                AdvKeyUpdate::Rotated
            }
            Some(_) => bail!("authenticated Xiaomi peer conflicts with stored adv-key identity"),
        };

        if update != AdvKeyUpdate::Unchanged {
            let mut next = self.state.clone();
            next.remote_keys.insert(next_entry.did.clone(), next_entry);
            persist_state(&self.path, &next)?;
            self.state = next;
        }
        Ok(update)
    }

    pub fn remove_remote(&mut self, did: &str) -> anyhow::Result<bool> {
        if !self.state.remote_keys.contains_key(did) {
            return Ok(false);
        }
        let mut next = self.state.clone();
        next.remote_keys.remove(did);
        persist_state(&self.path, &next)?;
        self.state = next;
        Ok(true)
    }
}

fn validate_identity(identity: &DeviceIdentity) -> anyhow::Result<()> {
    let subject = XiaomiCertificateSubject::parse(&identity.subject_cn)
        .context("validate local Xiaomi identity for adv-key store")?;
    if !subject.matches_account(&identity.uid) || subject.device_type != identity.device_type {
        bail!("local Xiaomi identity fields do not match its certificate subject");
    }
    Ok(())
}

fn validate_verified_peer(peer: &VerifiedXiaomiPeer, state: &AdvKeyState) -> anyhow::Result<()> {
    if !peer.subject.matches_account(&state.account_uid) {
        bail!("authenticated Xiaomi peer belongs to a different account");
    }
    if peer.subject.did == state.local_did {
        bail!("refusing to store the local Xiaomi device as a remote peer");
    }
    // Re-parse to apply the same component and device-type validation used for
    // certificate subjects without logging any identifier.
    let parsed = XiaomiCertificateSubject::parse(&peer.subject.common_name())?;
    if parsed != peer.subject {
        bail!("authenticated Xiaomi peer identity is malformed");
    }
    super::key_agree::validate_public_key_bytes(&peer.public_key)
        .context("validate authenticated Xiaomi peer public key")?;
    Ok(())
}

fn state_from_file(
    file: AdvKeyStoreFile,
    identity: &DeviceIdentity,
) -> anyhow::Result<(AdvKeyState, bool)> {
    if file.version != STORE_VERSION {
        bail!("unsupported Xiaomi adv-key store version {}", file.version);
    }
    if file.account_uid != identity.uid {
        bail!("Xiaomi adv-key store belongs to a different account");
    }
    let expected_local_did = identity.certificate_subject()?.did;
    let mut migrated = file.local_did == identity.did && file.local_did != expected_local_did;
    if file.local_did != expected_local_did && !migrated {
        bail!("Xiaomi adv-key store belongs to a different local device");
    }

    let local_key = decode_key(&file.local_key_base64, "local")?;
    let mut remote_keys = BTreeMap::new();
    for mut record in file.remote_keys {
        let expected_uid =
            crate::continuity::identity::x509::xiaomi_pairwise_uid(&file.account_uid, &record.did)?;
        if record.uid == file.account_uid {
            // Early Linux builds persisted the raw account UID. The enclosing
            // account-scoped store provides enough context for a safe upgrade.
            record.uid = expected_uid.clone();
            migrated = true;
        }
        if record.uid != expected_uid {
            bail!("remote Xiaomi adv-key belongs to a different account");
        }
        let subject = XiaomiCertificateSubject::from_certificate_fields(
            &record.uid,
            &record.did,
            record.device_type,
            record.ability,
        )
        .context("validate stored Xiaomi adv-key peer")?;
        if record.did == expected_local_did {
            bail!("Xiaomi adv-key store contains the local device as a remote peer");
        }
        let entry = RemoteAdvKey {
            uid: subject.uid,
            did: subject.did,
            device_type: subject.device_type,
            ability: subject.ability,
            key: decode_key(&record.key_base64, "remote")?,
        };
        if remote_keys.insert(entry.did.clone(), entry).is_some() {
            bail!("Xiaomi adv-key store contains a duplicate remote device");
        }
    }

    Ok((
        AdvKeyState {
            account_uid: file.account_uid,
            local_did: expected_local_did,
            local_key,
            remote_keys,
        },
        migrated,
    ))
}

fn file_from_state(state: &AdvKeyState) -> AdvKeyStoreFile {
    AdvKeyStoreFile {
        version: STORE_VERSION,
        account_uid: state.account_uid.clone(),
        local_did: state.local_did.clone(),
        local_key_base64: BASE64.encode(state.local_key),
        remote_keys: state
            .remote_keys
            .values()
            .map(|entry| StoredRemoteAdvKey {
                uid: entry.uid.clone(),
                did: entry.did.clone(),
                device_type: entry.device_type,
                ability: entry.ability,
                key_base64: BASE64.encode(entry.key),
            })
            .collect(),
    }
}

fn decode_key(encoded: &str, kind: &str) -> anyhow::Result<[u8; ADV_KEY_LEN]> {
    let bytes = BASE64
        .decode(encoded)
        .with_context(|| format!("decode {kind} Xiaomi advertising key"))?;
    bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("{kind} Xiaomi advertising key has invalid length"))
}

fn generate_key() -> [u8; ADV_KEY_LEN] {
    let mut key = [0u8; ADV_KEY_LEN];
    OsRng.fill_bytes(&mut key);
    key
}

fn persist_state(path: &Path, state: &AdvKeyState) -> anyhow::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        create_private_directory(parent)?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("xiaomi-adv-keys");
    let temporary = path.with_file_name(format!(".{file_name}.{}.tmp", uuid::Uuid::new_v4()));
    let bytes = serde_json::to_vec_pretty(&file_from_state(state))?;

    let result = (|| -> anyhow::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut output = options
            .open(&temporary)
            .context("create temporary Xiaomi adv-key store")?;
        output
            .write_all(&bytes)
            .context("write Xiaomi adv-key store")?;
        output.sync_all().context("sync Xiaomi adv-key store")?;
        protect_private_file(&temporary)?;
        std::fs::rename(&temporary, path).context("commit Xiaomi adv-key store")?;
        protect_private_file(path)?;
        Ok(())
    })();

    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

fn reject_non_regular_file(path: &Path) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            bail!("Xiaomi adv-key store must not be a symbolic link")
        }
        Ok(metadata) if !metadata.is_file() => bail!("Xiaomi adv-key store is not a regular file"),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("inspect Xiaomi adv-key store"),
    }
}

fn create_private_directory(path: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(path).context("create Xiaomi adv-key directory")?;
    let metadata = std::fs::symlink_metadata(path).context("inspect Xiaomi adv-key directory")?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        bail!("Xiaomi adv-key parent is not a private directory");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .context("protect Xiaomi adv-key directory")?;
    }
    Ok(())
}

fn protect_private_file(path: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .context("protect Xiaomi adv-key store")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::{ecdsa::SigningKey, SecretKey};

    fn scalar(value: u8) -> [u8; 32] {
        let mut bytes = [0u8; 32];
        bytes[31] = value;
        bytes
    }

    fn identity(uid: &str, did: &str, value: u8) -> DeviceIdentity {
        let signing = SigningKey::from(SecretKey::from_slice(&scalar(value)).unwrap());
        DeviceIdentity {
            private_key_hex: hex::encode(scalar(value)),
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
    fn creates_and_reloads_private_account_scoped_store() {
        let root = std::env::temp_dir().join(format!("xiaomi-adv-{}", uuid::Uuid::new_v4()));
        let path = root.join("adv-keys.json");
        let local = identity("same_user", "linux", 1);
        let mut store = AdvKeyStore::load_or_create(&path, &local).unwrap();
        let original_local = *store.local_key();
        assert!(path.exists());
        assert_eq!(
            store
                .record_authenticated_remote(&peer("same_user", "phone", 2), [0x22; 32])
                .unwrap(),
            AdvKeyUpdate::Inserted
        );
        assert_eq!(
            store
                .record_authenticated_remote(&peer("same_user", "tablet", 3), [0x33; 32])
                .unwrap(),
            AdvKeyUpdate::Inserted
        );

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

        let loaded = AdvKeyStore::load_or_create(&path, &local).unwrap();
        assert_eq!(loaded.local_key(), &original_local);
        assert_eq!(loaded.remote_key("phone"), Some(&[0x22; 32]));
        assert_eq!(loaded.remote_key("tablet"), Some(&[0x33; 32]));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rotates_keys_only_after_durable_update() {
        let root = std::env::temp_dir().join(format!("xiaomi-adv-rotate-{}", uuid::Uuid::new_v4()));
        let path = root.join("adv-keys.json");
        let local = identity("same_user", "linux", 1);
        let phone = peer("same_user", "phone", 2);
        let mut store = AdvKeyStore::load_or_create(&path, &local).unwrap();
        let old_local = *store.local_key();
        let new_local = store.rotate_local().unwrap();
        assert_ne!(old_local, new_local);
        assert_eq!(store.local_key(), &new_local);

        assert_eq!(
            store
                .record_authenticated_remote(&phone, [0x11; 32])
                .unwrap(),
            AdvKeyUpdate::Inserted
        );
        assert_eq!(
            store
                .record_authenticated_remote(&phone, [0x11; 32])
                .unwrap(),
            AdvKeyUpdate::Unchanged
        );
        assert_eq!(
            store
                .record_authenticated_remote(&phone, [0x44; 32])
                .unwrap(),
            AdvKeyUpdate::Rotated
        );
        assert_eq!(store.remote_key("phone"), Some(&[0x44; 32]));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_other_accounts_local_devices_and_duplicate_records() {
        let root =
            std::env::temp_dir().join(format!("xiaomi-adv-invalid-{}", uuid::Uuid::new_v4()));
        let path = root.join("adv-keys.json");
        let local = identity("same_user", "linux", 1);
        let mut store = AdvKeyStore::load_or_create(&path, &local).unwrap();
        assert!(store
            .record_authenticated_remote(&peer("other_user", "phone", 2), [0x22; 32])
            .is_err());
        assert!(store
            .record_authenticated_remote(&peer("same_user", "linux", 3), [0x33; 32])
            .is_err());

        let subject = XiaomiCertificateSubject::for_account("same_user", "phone", 4).unwrap();
        let record = StoredRemoteAdvKey {
            uid: subject.uid,
            did: subject.did,
            device_type: 4,
            ability: None,
            key_base64: BASE64.encode([0x55; 32]),
        };
        let corrupt = AdvKeyStoreFile {
            version: STORE_VERSION,
            account_uid: "same_user".into(),
            local_did: "linux".into(),
            local_key_base64: BASE64.encode([0x11; 32]),
            remote_keys: vec![record.clone(), record],
        };
        std::fs::write(&path, serde_json::to_vec(&corrupt).unwrap()).unwrap();
        assert!(AdvKeyStore::load_or_create(&path, &local).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_store_bound_to_another_account_or_device() {
        let root = std::env::temp_dir().join(format!("xiaomi-adv-owner-{}", uuid::Uuid::new_v4()));
        let path = root.join("adv-keys.json");
        let first = identity("first_user", "linux", 1);
        AdvKeyStore::load_or_create(&path, &first).unwrap();
        assert!(AdvKeyStore::load_or_create(&path, &identity("second_user", "linux", 2)).is_err());
        assert!(
            AdvKeyStore::load_or_create(&path, &identity("first_user", "other_linux", 3)).is_err()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_malformed_key_material() {
        let root = std::env::temp_dir().join(format!("xiaomi-adv-keylen-{}", uuid::Uuid::new_v4()));
        let path = root.join("adv-keys.json");
        std::fs::create_dir_all(&root).unwrap();
        let file = AdvKeyStoreFile {
            version: STORE_VERSION,
            account_uid: "same_user".into(),
            local_did: "linux".into(),
            local_key_base64: BASE64.encode([0x11; 31]),
            remote_keys: vec![],
        };
        std::fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
        assert!(AdvKeyStore::load_or_create(&path, &identity("same_user", "linux", 1)).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
