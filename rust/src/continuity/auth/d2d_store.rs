//! Persistent Xiaomi D2D session keys created by an authenticated DeviceAuth.
//!
//! HyperOS keeps the `D2DKeyContext` produced by AccountPair/DeviceAuth and
//! subsequently initiates a quick logical connection by sending its local key
//! index in `SyncInfo.device_key`.  The Linux peer must therefore retain the
//! shared session key together with both peers' key indices.  Losing this state
//! makes every later phone-initiated quick connection undecipherable even though
//! the certificate trust record is still present.
//!
//! The file is account- and local-device-scoped, mode `0600` on Unix, and is
//! accepted only when every usable record is bound to a certificate-authenticated
//! entry in [`TrustedPeerStore`].  This module intentionally implements no
//! `Debug` output for key-bearing types.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::{bail, Context};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::continuity::identity::{cert_enrol::DeviceIdentity, x509::VerifiedXiaomiPeer};
use super::{
    d2d_cipher::{DirectionalD2dKeys, D2D_KEY_LEN},
    peer_store::TrustedPeerStore,
};

const STORE_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum D2dKeyUpdate {
    Inserted,
    Unchanged,
    Replaced,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct D2dKeyStoreFile {
    version: u32,
    account_uid: String,
    local_did: String,
    records: BTreeMap<String, D2dKeyRecordFile>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct D2dKeyRecordFile {
    peer_uid: String,
    peer_did: String,
    peer_device_type: u32,
    peer_ability: Option<u32>,
    peer_public_key_sha256_b64: String,
    local_key_index: u32,
    peer_key_index: u32,
    shared_session_key_b64: String,
    updated_at_ms: i64,
}

/// One locally usable key context, with direction defined from Linux's point of
/// view.  It deliberately has no `Debug` implementation.
#[derive(Clone)]
pub struct StoredD2dKey {
    peer_did: String,
    local_key_index: u32,
    peer_key_index: u32,
    keys: DirectionalD2dKeys,
}

impl StoredD2dKey {
    pub fn peer_did(&self) -> &str {
        &self.peer_did
    }

    pub fn local_key_index(&self) -> u32 {
        self.local_key_index
    }

    pub fn peer_key_index(&self) -> u32 {
        self.peer_key_index
    }

    pub fn keys(&self) -> &DirectionalD2dKeys {
        &self.keys
    }

    pub fn into_keys(self) -> DirectionalD2dKeys {
        self.keys
    }
}

/// Account-scoped, atomically persisted D2D key store.
pub struct D2dKeyStore {
    path: PathBuf,
    file: D2dKeyStoreFile,
}

impl D2dKeyStore {
    /// Load this Linux identity's key contexts. Records whose certificate trust
    /// was removed or rotated are securely made unusable by pruning them before
    /// returning.
    pub fn load(
        path: impl Into<PathBuf>,
        identity: &DeviceIdentity,
        trusted_peers: &TrustedPeerStore,
    ) -> anyhow::Result<Self> {
        let path = path.into();
        let mut file = match std::fs::read(&path) {
            Ok(bytes) => {
                let file: D2dKeyStoreFile =
                    serde_json::from_slice(&bytes).context("decode Xiaomi D2D key store")?;
                protect_private_file(&path)?;
                file
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => D2dKeyStoreFile {
                version: STORE_VERSION,
                account_uid: identity.uid.clone(),
                local_did: identity.did.clone(),
                records: BTreeMap::new(),
            },
            Err(error) => return Err(error).context("read Xiaomi D2D key store"),
        };
        validate_header(&file, identity)?;

        let mut stale_ids = Vec::new();
        for (record_id, record) in &file.records {
            validate_record_shape(record_id, record)?;
            if !record_matches_trusted_peer(record, trusted_peers)? {
                stale_ids.push(record_id.clone());
            }
        }
        for record_id in &stale_ids {
            file.records.remove(record_id);
        }

        let store = Self { path, file };
        if !stale_ids.is_empty() {
            store
                .persist()
                .context("prune stale Xiaomi D2D key records")?;
        }
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn len(&self) -> usize {
        self.file.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.file.records.is_empty()
    }

    /// Store the shared session key only after certificate-backed DeviceAuth has
    /// completed and the exact peer is present in `trusted_peers`.
    pub fn record_device_auth(
        &mut self,
        peer: &VerifiedXiaomiPeer,
        local_key_index: u32,
        peer_key_index: u32,
        shared_session_key: [u8; D2D_KEY_LEN],
        trusted_peers: &TrustedPeerStore,
    ) -> anyhow::Result<D2dKeyUpdate> {
        if local_key_index == 0 || peer_key_index == 0 {
            bail!("Xiaomi D2D key indices must not be zero");
        }
        if !peer.subject.matches_account(&self.file.account_uid) {
            bail!("authenticated Xiaomi D2D peer belongs to a different account");
        }
        let trusted = trusted_peers
            .get(&peer.subject.did)
            .context("authenticated Xiaomi peer is absent from trusted-peer store")?;
        if trusted.uid != peer.subject.uid
            || trusted.did != peer.subject.did
            || trusted.device_type != peer.subject.device_type
            || trusted.ability != peer.subject.ability
            || trusted.public_key_bytes()?.as_slice() != peer.public_key.as_slice()
        {
            bail!("authenticated Xiaomi peer does not match trusted certificate state");
        }

        let now_ms = chrono::Utc::now().timestamp_millis().max(1);
        let record = D2dKeyRecordFile {
            peer_uid: peer.subject.uid.clone(),
            peer_did: peer.subject.did.clone(),
            peer_device_type: peer.subject.device_type,
            peer_ability: peer.subject.ability,
            peer_public_key_sha256_b64: public_key_fingerprint(&peer.public_key),
            local_key_index,
            peer_key_index,
            shared_session_key_b64: BASE64.encode(shared_session_key),
            updated_at_ms: now_ms,
        };
        let record_id = record_id(&record.peer_did, record.peer_key_index);
        validate_record_shape(&record_id, &record)?;

        let update = match self.file.records.get(&record_id) {
            None => D2dKeyUpdate::Inserted,
            Some(current) if current == &record => D2dKeyUpdate::Unchanged,
            Some(_) => D2dKeyUpdate::Replaced,
        };
        if update == D2dKeyUpdate::Unchanged {
            return Ok(update);
        }

        self.file.records.insert(record_id, record);
        // Do not prune certificate-valid D2D contexts automatically. HyperOS
        // can keep reusing an older per-peer key indefinitely, even after it
        // has issued many newer contexts. Removing that old record creates a
        // permanent quick-connect deadlock because the phone does not fall
        // back to DeviceAuth when the remote peer has forgotten its key.
        self.persist()?;
        Ok(update)
    }

    /// Resolve a phone-initiated quick connection. HyperOS sends its own local
    /// key index, which is `peer_key_index` from Linux's stored perspective.
    pub fn find_inbound(&self, peer_did: &str, peer_key_index: u32) -> Option<StoredD2dKey> {
        if peer_key_index == 0 {
            return None;
        }
        let record = self
            .file
            .records
            .get(&record_id(peer_did, peer_key_index))?;
        decode_stored_key(record).ok()
    }

    /// Return every authenticated key context whose advertised key index
    /// matches a phone-initiated quick connection.
    ///
    /// Xiaomi's physical `DeviceInfo.device_id` is discovery/routing metadata;
    /// real HyperOS devices do not bind it to the certificate DID.  Callers
    /// must therefore authenticate the quick-connect ciphertext with these
    /// candidates and accept exactly one successful key, rather than trusting
    /// the physical identifier.  The store is already account/local-identity
    /// scoped and pruned against `TrustedPeerStore` during load.
    pub fn inbound_candidates(&self, advertised_key_index: u32) -> Vec<StoredD2dKey> {
        if advertised_key_index == 0 {
            return Vec::new();
        }
        self.file
            .records
            .values()
            // HyperOS versions observed in the field disagree about whether
            // SyncInfo.device_key names the sender's or receiver's slot.  Both
            // indices are non-secret selectors; AES-GCM authentication below
            // remains the authority for choosing the session.
            .filter(|record| {
                record.peer_key_index == advertised_key_index
                    || record.local_key_index == advertised_key_index
            })
            .filter_map(|record| decode_stored_key(record).ok())
            .collect()
    }

    /// Return every locally trusted D2D context that may authenticate an
    /// inbound quick connection, ordered by the advertised selector first and
    /// then by recency.
    ///
    /// `SyncInfo.device_key` is an opaque, small native selector on the
    /// HyperOS versions observed so far; it is not either DeviceAuth `u32` key
    /// index.  It therefore must not be used as an authorization boundary.
    /// Every returned record is already scoped to this Xiaomi account and
    /// Linux identity and bound to a currently trusted certificate.  Callers
    /// must still require AES-GCM authentication of *both* encrypted quick
    /// fields and reject ambiguous matches.
    pub fn inbound_authentication_candidates(&self, advertised_selector: u32) -> Vec<StoredD2dKey> {
        let mut records: Vec<_> = self.file.records.iter().collect();
        records.sort_by(|(id_a, a), (id_b, b)| {
            let a_matches = advertised_selector != 0
                && (a.peer_key_index == advertised_selector
                    || a.local_key_index == advertised_selector);
            let b_matches = advertised_selector != 0
                && (b.peer_key_index == advertised_selector
                    || b.local_key_index == advertised_selector);
            (!a_matches)
                .cmp(&(!b_matches))
                .then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
                .then_with(|| id_a.cmp(id_b))
        });
        records
            .into_iter()
            .filter_map(|(_, record)| decode_stored_key(record).ok())
            .collect()
    }

    /// Return the newest authenticated key context for a Linux-initiated quick
    /// connection to this peer.
    pub fn latest_for_peer(&self, peer_did: &str) -> Option<StoredD2dKey> {
        self.file
            .records
            .values()
            .filter(|record| record.peer_did == peer_did)
            .max_by_key(|record| record.updated_at_ms)
            .and_then(|record| decode_stored_key(record).ok())
    }

    pub fn remove_peer(&mut self, peer_did: &str) -> anyhow::Result<usize> {
        let before = self.file.records.len();
        self.file
            .records
            .retain(|_, record| record.peer_did != peer_did);
        let removed = before.saturating_sub(self.file.records.len());
        if removed != 0 {
            self.persist()?;
        }
        Ok(removed)
    }

    fn persist(&self) -> anyhow::Result<()> {
        validate_header_for_values(&self.file, &self.file.account_uid, &self.file.local_did)?;
        for (record_id, record) in &self.file.records {
            validate_record_shape(record_id, record)?;
        }
        if let Some(parent) = self.path.parent() {
            create_private_directory(parent)?;
        }
        let file_name = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("xiaomi-d2d-keys");
        let temporary = self
            .path
            .with_file_name(format!(".{file_name}.{}.tmp", uuid::Uuid::new_v4()));
        std::fs::write(&temporary, serde_json::to_vec_pretty(&self.file)?)
            .context("write Xiaomi D2D key store")?;
        protect_private_file(&temporary)?;
        if let Err(error) = std::fs::rename(&temporary, &self.path) {
            let _ = std::fs::remove_file(&temporary);
            return Err(error).context("commit Xiaomi D2D key store");
        }
        Ok(())
    }
}

fn validate_header(file: &D2dKeyStoreFile, identity: &DeviceIdentity) -> anyhow::Result<()> {
    validate_header_for_values(file, &identity.uid, &identity.did)
}

fn validate_header_for_values(
    file: &D2dKeyStoreFile,
    account_uid: &str,
    local_did: &str,
) -> anyhow::Result<()> {
    if file.version != STORE_VERSION {
        bail!("unsupported Xiaomi D2D key store version {}", file.version);
    }
    if file.account_uid != account_uid {
        bail!("Xiaomi D2D key store belongs to a different account");
    }
    if file.local_did != local_did {
        bail!("Xiaomi D2D key store belongs to a different local device");
    }
    Ok(())
}

fn validate_record_shape(record_id_value: &str, record: &D2dKeyRecordFile) -> anyhow::Result<()> {
    if record.peer_uid.is_empty() || record.peer_did.is_empty() || record.peer_device_type == 0 {
        bail!("Xiaomi D2D key record has an invalid peer identity");
    }
    if record.local_key_index == 0 || record.peer_key_index == 0 {
        bail!("Xiaomi D2D key record has a zero key index");
    }
    if record.updated_at_ms <= 0 {
        bail!("Xiaomi D2D key record has an invalid update time");
    }
    if record_id_value != record_id(&record.peer_did, record.peer_key_index) {
        bail!("Xiaomi D2D key store has a mismatched record id");
    }
    let fingerprint = BASE64
        .decode(&record.peer_public_key_sha256_b64)
        .context("decode Xiaomi D2D peer-key fingerprint")?;
    if fingerprint.len() != 32 {
        bail!("Xiaomi D2D peer-key fingerprint has invalid length");
    }
    let key = BASE64
        .decode(&record.shared_session_key_b64)
        .context("decode Xiaomi D2D shared session key")?;
    if key.len() != D2D_KEY_LEN {
        bail!("Xiaomi D2D shared session key has invalid length");
    }
    Ok(())
}

fn record_matches_trusted_peer(
    record: &D2dKeyRecordFile,
    trusted_peers: &TrustedPeerStore,
) -> anyhow::Result<bool> {
    let Some(trusted) = trusted_peers.get(&record.peer_did) else {
        return Ok(false);
    };
    if trusted.uid != record.peer_uid
        || trusted.did != record.peer_did
        || trusted.device_type != record.peer_device_type
        || trusted.ability != record.peer_ability
    {
        return Ok(false);
    }
    Ok(public_key_fingerprint(&trusted.public_key_bytes()?) == record.peer_public_key_sha256_b64)
}

fn decode_stored_key(record: &D2dKeyRecordFile) -> anyhow::Result<StoredD2dKey> {
    let bytes = BASE64
        .decode(&record.shared_session_key_b64)
        .context("decode Xiaomi D2D shared session key")?;
    let session_key: [u8; D2D_KEY_LEN] = bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("Xiaomi D2D shared session key has invalid length"))?;
    Ok(StoredD2dKey {
        peer_did: record.peer_did.clone(),
        local_key_index: record.local_key_index,
        peer_key_index: record.peer_key_index,
        keys: DirectionalD2dKeys::from_shared_session_key(session_key),
    })
}

fn record_id(peer_did: &str, peer_key_index: u32) -> String {
    let mut digest = Sha256::new();
    digest.update(peer_did.as_bytes());
    digest.update([0]);
    digest.update(peer_key_index.to_be_bytes());
    hex::encode(digest.finalize())
}

fn public_key_fingerprint(public_key: &[u8]) -> String {
    BASE64.encode(Sha256::digest(public_key))
}

fn create_private_directory(path: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(path).context("create Xiaomi D2D key directory")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .context("protect Xiaomi D2D key directory")?;
    }
    Ok(())
}

fn protect_private_file(path: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .context("protect Xiaomi D2D key store")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::SigningKey;
    use rand::rngs::OsRng;

    use crate::continuity::{
        auth::peer_store::TrustedPeerStore,
        identity::x509::{VerifiedXiaomiPeer, XiaomiCertificateSubject},
    };

    fn fixture() -> (
        PathBuf,
        DeviceIdentity,
        VerifiedXiaomiPeer,
        TrustedPeerStore,
    ) {
        let root = std::env::temp_dir().join(format!("xiaomi-d2d-store-{}", uuid::Uuid::new_v4()));
        let identity = DeviceIdentity::generate("account", "linux-did", 4).unwrap();
        let signing = SigningKey::random(&mut OsRng);
        let public_key: [u8; 65] = signing
            .verifying_key()
            .to_encoded_point(false)
            .as_bytes()
            .try_into()
            .unwrap();
        let peer = VerifiedXiaomiPeer {
            subject: XiaomiCertificateSubject::for_account("account", "phone-did", 1).unwrap(),
            public_key,
        };
        let mut trusted = TrustedPeerStore::load(root.join("trusted.json"), &identity).unwrap();
        trusted.record_account_pair(&peer).unwrap();
        (root, identity, peer, trusted)
    }

    #[test]
    fn authenticated_key_roundtrips_by_remote_index() {
        let (root, identity, peer, trusted) = fixture();
        let path = root.join("d2d.json");
        let mut store = D2dKeyStore::load(&path, &identity, &trusted).unwrap();
        assert_eq!(
            store
                .record_device_auth(&peer, 17, 31, [0x55; D2D_KEY_LEN], &trusted)
                .unwrap(),
            D2dKeyUpdate::Inserted
        );

        let loaded = D2dKeyStore::load(&path, &identity, &trusted).unwrap();
        let key = loaded.find_inbound(&peer.subject.did, 31).unwrap();
        assert_eq!(key.local_key_index(), 17);
        assert_eq!(key.peer_key_index(), 31);
        let envelope = key.keys().seal_outbound(b"quick-connect").unwrap();
        assert_eq!(
            key.keys().open_inbound(&envelope).unwrap(),
            b"quick-connect"
        );
        assert!(loaded.find_inbound(&peer.subject.did, 32).is_none());
        let candidates = loaded.inbound_candidates(31);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].peer_did(), peer.subject.did);
        assert_eq!(candidates[0].local_key_index(), 17);
        assert_eq!(loaded.inbound_candidates(17).len(), 1);
        assert!(loaded.inbound_candidates(0).is_empty());
        assert!(loaded.inbound_candidates(32).is_empty());
        assert_eq!(loaded.inbound_authentication_candidates(31).len(), 1);
        assert_eq!(loaded.inbound_authentication_candidates(78).len(), 1);
        assert_eq!(loaded.inbound_authentication_candidates(0).len(), 1);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn store_is_bound_to_account_and_local_did() {
        let (root, identity, peer, trusted) = fixture();
        let path = root.join("d2d.json");
        let mut store = D2dKeyStore::load(&path, &identity, &trusted).unwrap();
        store
            .record_device_auth(&peer, 7, 9, [1; D2D_KEY_LEN], &trusted)
            .unwrap();

        let other_account = DeviceIdentity::generate("other", "linux-did", 4).unwrap();
        let other_local = DeviceIdentity::generate("account", "other-linux", 4).unwrap();
        assert!(D2dKeyStore::load(&path, &other_account, &trusted).is_err());
        assert!(D2dKeyStore::load(&path, &other_local, &trusted).is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn retains_more_than_eight_keys_for_a_trusted_peer() {
        let (root, identity, peer, trusted) = fixture();
        let path = root.join("d2d.json");
        let mut store = D2dKeyStore::load(&path, &identity, &trusted).unwrap();

        for peer_key_index in 1..=12 {
            store
                .record_device_auth(
                    &peer,
                    1_000 + peer_key_index,
                    peer_key_index,
                    [peer_key_index as u8; D2D_KEY_LEN],
                    &trusted,
                )
                .unwrap();
        }

        let loaded = D2dKeyStore::load(&path, &identity, &trusted).unwrap();
        assert_eq!(loaded.len(), 12);
        assert!(loaded.find_inbound(&peer.subject.did, 1).is_some());
        assert!(loaded.find_inbound(&peer.subject.did, 12).is_some());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn certificate_rotation_prunes_old_session_key() {
        let (root, identity, peer, mut trusted) = fixture();
        let path = root.join("d2d.json");
        let mut store = D2dKeyStore::load(&path, &identity, &trusted).unwrap();
        store
            .record_device_auth(&peer, 7, 9, [1; D2D_KEY_LEN], &trusted)
            .unwrap();

        let signing = SigningKey::random(&mut OsRng);
        let rotated = VerifiedXiaomiPeer {
            subject: peer.subject.clone(),
            public_key: signing
                .verifying_key()
                .to_encoded_point(false)
                .as_bytes()
                .try_into()
                .unwrap(),
        };
        assert_eq!(
            trusted.record_account_pair(&rotated).unwrap(),
            crate::continuity::auth::peer_store::TrustUpdate::Rotated
        );
        let loaded = D2dKeyStore::load(&path, &identity, &trusted).unwrap();
        assert!(loaded.is_empty());
        let _ = std::fs::remove_dir_all(root);
    }
}
