//! 按账号及认证身份存储 D2D 会话密钥。
//!
//! HyperOS 会保留 AccountPair/DeviceAuth 产出的 `D2DKeyContext`，并在后续发起
//! 快速逻辑连接时于 `SyncInfo.device_key` 中填入其本地密钥索引。因此本端必须同时
//! 保存共享会话密钥与双方密钥索引；若丢失该状态，即便证书信任记录仍在，后续手机发起的
//! 快速连接也将无法解密。
//!
//! 本文件按账号与本机设备隔离，在 Unix 上权限为 `0600`，且仅当每条可用记录均绑定至
//! [`TrustedPeerStore`] 中已通过证书认证的条目时才被接受。本模块刻意不为含密钥类型
//! 实现 `Debug`。

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::{bail, Context};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::identity::{cert_enrol::DeviceIdentity, x509::VerifiedXiaomiPeer};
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

/// 单个本地可用的密钥上下文（方向按本端视角定义）；刻意不实现 `Debug`。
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

static D2D_STORE_IO_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 按账号隔离、原子持久化的 D2D 密钥存储。
pub struct D2dKeyStore {
    path: PathBuf,
    file: D2dKeyStoreFile,
}

impl D2dKeyStore {
    /// 只读读取所有 D2D 记录并按目标 `peer_key_index` 精确匹配与更新时间倒序返回，供出站路由回退使用。
    pub fn load_fallback_records(
        path: &Path,
        target_peer_key_index: u32,
    ) -> Vec<(u32, u32, DirectionalD2dKeys)> {
        let Ok(bytes) = std::fs::read(path) else {
            return Vec::new();
        };
        let Ok(file) = serde_json::from_slice::<D2dKeyStoreFile>(&bytes) else {
            return Vec::new();
        };
        let mut list: Vec<(bool, i64, u32, u32, DirectionalD2dKeys)> = Vec::new();
        for rec in file.records.values() {
            let Ok(sk) = BASE64.decode(&rec.shared_session_key_b64) else {
                continue;
            };
            let Ok(sk): Result<[u8; D2D_KEY_LEN], _> = sk.try_into() else {
                continue;
            };
            let exact = target_peer_key_index != 0 && rec.peer_key_index == target_peer_key_index;
            list.push((
                exact,
                rec.updated_at_ms,
                rec.local_key_index,
                rec.peer_key_index,
                DirectionalD2dKeys::from_shared_session_key(sk),
            ));
        }
        list.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        list.into_iter()
            .map(|(_, _, l_idx, p_idx, k)| (l_idx, p_idx, k))
            .collect()
    }

    /// 读取每个对端 DID 最新一条 D2D 密钥与 `peer_key_index`，供 BLE 入站解密使用。
    pub fn load_all_newest_by_peer(
        path: &Path,
    ) -> std::collections::HashMap<String, ([u8; D2D_KEY_LEN], u32)> {
        let mut map: std::collections::HashMap<String, ([u8; D2D_KEY_LEN], u32, i64)> =
            std::collections::HashMap::new();
        let Ok(bytes) = std::fs::read(path) else {
            return std::collections::HashMap::new();
        };
        let Ok(file) = serde_json::from_slice::<D2dKeyStoreFile>(&bytes) else {
            return std::collections::HashMap::new();
        };
        for rec in file.records.values() {
            let Ok(sk) = BASE64.decode(&rec.shared_session_key_b64) else {
                continue;
            };
            let Ok(arr): Result<[u8; D2D_KEY_LEN], _> = sk.try_into() else {
                continue;
            };
            let entry = (arr, rec.peer_key_index, rec.updated_at_ms);
            map.entry(rec.peer_did.clone())
                .and_modify(|existing| {
                    if rec.updated_at_ms > existing.2 {
                        *existing = entry;
                    }
                })
                .or_insert(entry);
        }
        map.into_iter()
            .map(|(k, (arr, pk_idx, _))| (k, (arr, pk_idx)))
            .collect()
    }

    /// 读取指定对端 DID 最新一条 D2D 会话密钥及 `peer_key_index`。
    pub fn load_newest_for_peer(path: &Path, peer_did: &str) -> Option<([u8; D2D_KEY_LEN], u32)> {
        let bytes = std::fs::read(path).ok()?;
        let file: D2dKeyStoreFile = serde_json::from_slice(&bytes).ok()?;
        let mut newest: Option<([u8; D2D_KEY_LEN], u32, i64)> = None;
        for rec in file.records.values() {
            if rec.peer_did != peer_did {
                continue;
            }
            let Ok(sk) = BASE64.decode(&rec.shared_session_key_b64) else {
                continue;
            };
            let Ok(arr): Result<[u8; D2D_KEY_LEN], _> = sk.try_into() else {
                continue;
            };
            if newest
                .as_ref()
                .map_or(true, |(_, _, prev)| rec.updated_at_ms > *prev)
            {
                newest = Some((arr, rec.peer_key_index, rec.updated_at_ms));
            }
        }
        newest.map(|(k, idx, _)| (k, idx))
    }

    /// 基于已有对端模板记录原子写入更新后的 D2D 会话密钥。
    pub fn update_peer_key(
        path: &Path,
        peer_did: &str,
        key: [u8; D2D_KEY_LEN],
        peer_key_index: u32,
        local_key_index: Option<u32>,
    ) -> bool {
        if peer_did.is_empty() || peer_key_index == 0 {
            return false;
        }
        let Ok(_guard) = crate::util::lock_policy::lock_required(&D2D_STORE_IO_LOCK, "D2D 密钥事务") else { return false; };
        let Ok(bytes) = std::fs::read(path) else {
            return false;
        };
        let Ok(mut file) = serde_json::from_slice::<D2dKeyStoreFile>(&bytes) else {
            return false;
        };
        let mut template: Option<D2dKeyRecordFile> = None;
        for rec in file.records.values() {
            if rec.peer_did == peer_did
                && template
                    .as_ref()
                    .map_or(true, |prev| rec.updated_at_ms >= prev.updated_at_ms)
            {
                template = Some(rec.clone());
            }
        }
        let Some(mut rec) = template else {
            return false;
        };
        if let Some(l_idx) = local_key_index.filter(|&v| v != 0) {
            rec.local_key_index = l_idx;
        }
        rec.peer_key_index = peer_key_index;
        rec.shared_session_key_b64 = BASE64.encode(key);
        rec.updated_at_ms = crate::util::clock::unix_ms_i64().max(1);
        let id = record_id(peer_did, peer_key_index);
        file.records.insert(id, rec);
        let store = Self {
            path: path.to_path_buf(),
            file,
        };
        store.persist_locked().is_ok()
    }
    /// 加载本机身份对应的密钥上下文；证书信任已移除或轮换的记录会在返回前被裁剪清理，使其不可用。
    pub fn load(
        path: impl Into<PathBuf>,
        identity: &DeviceIdentity,
        trusted_peers: &TrustedPeerStore,
    ) -> anyhow::Result<Self> {
        let path = path.into();
        let _guard = crate::util::lock_policy::lock_required(&D2D_STORE_IO_LOCK, "D2D 密钥事务")?;
        Self::load_locked(path, &identity.uid, &identity.did, trusted_peers)
    }

    /// 调用者持有存储事务锁，覆盖读取、信任裁剪及可能的落盘。
    fn load_locked(
        path: PathBuf,
        account_uid: &str,
        local_did: &str,
        trusted_peers: &TrustedPeerStore,
    ) -> anyhow::Result<Self> {
        let mut file = match std::fs::read(&path) {
            Ok(bytes) => {
                let file: D2dKeyStoreFile =
                    serde_json::from_slice(&bytes).context("decode Xiaomi D2D key store")?;
                protect_private_file(&path)?;
                file
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => D2dKeyStoreFile {
                version: STORE_VERSION,
                account_uid: account_uid.to_owned(),
                local_did: local_did.to_owned(),
                records: BTreeMap::new(),
            },
            Err(error) => return Err(error).context("read Xiaomi D2D key store"),
        };
        validate_header_for_values(&file, account_uid, local_did)?;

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
                .persist_locked()
                .context("prune stale Xiaomi D2D key records")?;
        }
        Ok(store)
    }

#[cfg(target_os = "linux")]
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn len(&self) -> usize {
        self.file.records.len()
    }

#[cfg(target_os = "linux")]
    pub fn is_empty(&self) -> bool {
        self.file.records.is_empty()
    }

    /// 仅在证书背书的 DeviceAuth 完成且目标对端存在于 `trusted_peers` 中时才保存共享会话密钥。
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

        // 每条握手持有自己的快照；提交前在同一事务门禁中重读最新记录，
        // 避免覆盖并发快速连接持久化的有效上下文。
        let _guard = crate::util::lock_policy::lock_required(&D2D_STORE_IO_LOCK, "D2D 密钥事务")?;
        self.file = Self::load_locked(
            self.path.clone(),
            &self.file.account_uid,
            &self.file.local_did,
            trusted_peers,
        )?.file;
        let now_ms = crate::util::clock::unix_ms_i64().max(1);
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
        // 不得自动清理证书仍有效的 D2D 上下文。HyperOS 即便已签发许多更新的上下文，
        // 仍可能无限期继续复用较早的对端密钥；若移除旧记录，对端不会因远端忘记密钥而
        // 回退到 DeviceAuth，从而造成永久性的快速连接死锁。
        self.persist_locked()?;
        Ok(update)
    }

    /// 返回仍与当前可信证书绑定的 D2D 记录。线上 `SyncInfo.device_key` 在已验证的
    /// HyperOS 行为中可能只是小型选择器，不等于 DeviceAuth 任一 u32 索引；
    /// 选择器和记录新旧仅用于排序，调用方仍须认证两个 AES-GCM 字段并拒绝多重匹配。
    /// 读取时再次核对证书，避免内存中的旧 D2D 记录跨过证书轮换或信任撤销。
    pub fn inbound_authentication_candidates(
        &self,
        advertised_selector: u32,
        trusted_peers: &TrustedPeerStore,
    ) -> Vec<StoredD2dKey> {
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
            .filter_map(|(_, record)| {
                if !record_matches_trusted_peer(record, trusted_peers).ok()? {
                    return None;
                }
                decode_stored_key(record).ok()
            })
            .collect()
    }

    fn persist_locked(&self) -> anyhow::Result<()> {
        validate_header_for_values(&self.file, &self.file.account_uid, &self.file.local_did)?;
        for (record_id, record) in &self.file.records {
            validate_record_shape(record_id, record)?;
        }
        if let Some(parent) = self.path.parent() {
            create_private_directory(parent)?;
        }
        crate::util::atomic_file::write(&self.path, &serde_json::to_vec_pretty(&self.file)?)
            .context("commit Xiaomi D2D key store")?;
        Ok(())
    }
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
    #[cfg(not(unix))]
    let _ = path;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .context("protect Xiaomi D2D key store")?;
    }
    Ok(())
}

