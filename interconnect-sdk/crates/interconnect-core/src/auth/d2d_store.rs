//! 按账号及认证身份存储 D2D 会话密钥。
//!
//! HyperOS 会保留 AccountPair/DeviceAuth 产出的 `D2DKeyContext`，并在后续发起
//! 快速逻辑连接时于 `SyncInfo.device_key` 中填入其本地密钥索引。因此本端必须同时
//! 保存共享会话密钥与双方密钥索引；若丢失该状态，即便证书信任记录仍在，后续手机发起的
//! 快速连接也将无法解密。
//!
//! 本文件按账号与本机设备隔离，在 Unix 上权限为 `0600`，且仅当每条可用记录均绑定至
//! [`TrustedPeerStore`] 中已通过证书认证的非本机条目时才被接受。进程内通过有界文件指纹
//! 缓存共享已解码的紧凑记录切片，避免每次握手重复读盘、反序列化及椭圆曲线校验。
//! 本模块刻意不为含密钥类型实现 `Debug`。

use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::{bail, Context};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{
    d2d_cipher::{DirectionalD2dKeys, D2D_KEY_LEN},
    peer_store::TrustedPeerStore,
};
use crate::identity::{cert_enrol::DeviceIdentity, x509::VerifiedXiaomiPeer};

const STORE_VERSION: u32 = 1;
const MAX_CACHED_STORES: usize = 16;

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

/// 已完成格式与密码学字段解码的紧凑内存记录，跨并发握手通过 `Arc<ParsedD2dStore>` 共享。
#[derive(Clone, PartialEq, Eq)]
struct ValidatedD2dRecord {
    record_id: [u8; 32],
    peer_uid: Arc<str>,
    peer_did: Arc<str>,
    peer_device_type: u32,
    peer_ability: Option<u32>,
    peer_public_key_sha256: [u8; 32],
    local_key_index: u32,
    peer_key_index: u32,
    shared_session_key: [u8; D2D_KEY_LEN],
    updated_at_ms: i64,
}

struct ParsedD2dStore {
    version: u32,
    account_uid: Arc<str>,
    local_did: Arc<str>,
    /// 按 `record_id` 升序排列，保证与磁盘 `BTreeMap` 的键顺序一致。
    records: Vec<ValidatedD2dRecord>,
}

impl ParsedD2dStore {
    fn empty(account_uid: &str, local_did: &str) -> Self {
        Self {
            version: STORE_VERSION,
            account_uid: Arc::from(account_uid),
            local_did: Arc::from(local_did),
            records: Vec::new(),
        }
    }

    fn to_file(&self) -> D2dKeyStoreFile {
        let mut records = BTreeMap::new();
        for rec in &self.records {
            records.insert(
                hex::encode(rec.record_id),
                D2dKeyRecordFile {
                    peer_uid: rec.peer_uid.to_string(),
                    peer_did: rec.peer_did.to_string(),
                    peer_device_type: rec.peer_device_type,
                    peer_ability: rec.peer_ability,
                    peer_public_key_sha256_b64: BASE64.encode(rec.peer_public_key_sha256),
                    local_key_index: rec.local_key_index,
                    peer_key_index: rec.peer_key_index,
                    shared_session_key_b64: BASE64.encode(rec.shared_session_key),
                    updated_at_ms: rec.updated_at_ms,
                },
            );
        }
        D2dKeyStoreFile {
            version: self.version,
            account_uid: self.account_uid.to_string(),
            local_did: self.local_did.to_string(),
            records,
        }
    }
}

/// 文件变更指纹；Unix 上覆盖原子 rename 换 inode 与原地覆写纳秒时间戳两种情况。
#[cfg(unix)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    dev: u64,
    ino: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

#[cfg(unix)]
fn file_stamp(meta: &std::fs::Metadata) -> FileStamp {
    use std::os::unix::fs::MetadataExt;
    FileStamp {
        len: meta.len(),
        dev: meta.dev(),
        ino: meta.ino(),
        mtime: meta.mtime(),
        mtime_nsec: meta.mtime_nsec(),
        ctime: meta.ctime(),
        ctime_nsec: meta.ctime_nsec(),
    }
}

#[cfg(not(unix))]
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<std::time::SystemTime>,
}

#[cfg(not(unix))]
fn file_stamp(meta: &std::fs::Metadata) -> FileStamp {
    FileStamp {
        len: meta.len(),
        modified: meta.modified().ok(),
    }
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

static D2D_STORE_IO_LOCK: Mutex<()> = Mutex::new(());
/// 仅在持有 `D2D_STORE_IO_LOCK` 时读写，按路径缓存最新已校验的只读快照。
static D2D_PARSED_CACHE: Mutex<Vec<(PathBuf, FileStamp, Arc<ParsedD2dStore>)>> =
    Mutex::new(Vec::new());

fn cache_get(path: &Path, stamp: FileStamp) -> Option<Arc<ParsedD2dStore>> {
    let mut cache = D2D_PARSED_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let pos = cache.iter().position(|(p, _, _)| p == path)?;
    if cache[pos].1 != stamp {
        cache.remove(pos);
        return None;
    }
    let entry = cache.remove(pos);
    let store = Arc::clone(&entry.2);
    cache.push(entry);
    Some(store)
}

fn cache_put(path: &Path, stamp: FileStamp, store: Arc<ParsedD2dStore>) {
    let mut cache = D2D_PARSED_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(pos) = cache.iter().position(|(p, _, _)| p == path) {
        cache.remove(pos);
    }
    while cache.len() >= MAX_CACHED_STORES {
        cache.remove(0);
    }
    cache.push((path.to_path_buf(), stamp, store));
}

fn cache_remove(path: &Path) {
    let mut cache = D2D_PARSED_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.retain(|(p, _, _)| p != path);
}

fn intern_arc_str(pool: &mut HashMap<String, Arc<str>>, value: String) -> Arc<str> {
    if let Some(existing) = pool.get(&value) {
        return Arc::clone(existing);
    }
    let shared: Arc<str> = Arc::from(value.as_str());
    pool.insert(value, Arc::clone(&shared));
    shared
}

fn parse_validated_store(file: D2dKeyStoreFile) -> anyhow::Result<ParsedD2dStore> {
    if file.version != STORE_VERSION {
        bail!("unsupported Xiaomi D2D key store version {}", file.version);
    }
    let mut pool = HashMap::new();
    let mut records = Vec::with_capacity(file.records.len());
    for (record_id_hex, record) in file.records {
        let validated = parse_validated_record(&record_id_hex, record, &mut pool)?;
        records.push(validated);
    }
    records.sort_by_key(|r| r.record_id);
    Ok(ParsedD2dStore {
        version: file.version,
        account_uid: Arc::from(file.account_uid.as_str()),
        local_did: Arc::from(file.local_did.as_str()),
        records,
    })
}

fn load_cached_validated_locked(path: &Path) -> anyhow::Result<Option<Arc<ParsedD2dStore>>> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            cache_remove(path);
            return Ok(None);
        }
        Err(error) => return Err(error).context("read Xiaomi D2D key store"),
    };
    let stamp = file_stamp(&meta);
    if let Some(cached) = cache_get(path, stamp) {
        return Ok(Some(cached));
    }
    let bytes = std::fs::read(path).context("read Xiaomi D2D key store")?;
    let file: D2dKeyStoreFile =
        serde_json::from_slice(&bytes).context("decode Xiaomi D2D key store")?;
    protect_private_file(path)?;
    let parsed = Arc::new(parse_validated_store(file)?);
    let final_stamp = std::fs::metadata(path)
        .map(|m| file_stamp(&m))
        .unwrap_or(stamp);
    cache_put(path, final_stamp, Arc::clone(&parsed));
    Ok(Some(parsed))
}

/// 按账号隔离、原子持久化的 D2D 密钥存储。
pub struct D2dKeyStore {
    path: PathBuf,
    store: Arc<ParsedD2dStore>,
}

impl D2dKeyStore {
    /// 只读读取所有 D2D 记录并按目标 `peer_key_index` 精确匹配与更新时间倒序返回，供出站路由回退使用。
    pub fn load_fallback_records(
        path: &Path,
        target_peer_key_index: u32,
    ) -> Vec<(u32, u32, DirectionalD2dKeys)> {
        if let Ok(_guard) = crate::util::lock_policy::lock_required(&D2D_STORE_IO_LOCK, "D2D 密钥事务") {
            match load_cached_validated_locked(path) {
                Ok(Some(store)) => {
                    let mut list: Vec<(bool, i64, u32, u32, [u8; D2D_KEY_LEN])> = store
                        .records
                        .iter()
                        .map(|rec| {
                            let exact = target_peer_key_index != 0
                                && rec.peer_key_index == target_peer_key_index;
                            (
                                exact,
                                rec.updated_at_ms,
                                rec.local_key_index,
                                rec.peer_key_index,
                                rec.shared_session_key,
                            )
                        })
                        .collect();
                    list.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
                    return list
                        .into_iter()
                        .map(|(_, _, l_idx, p_idx, sk)| {
                            (l_idx, p_idx, DirectionalD2dKeys::from_shared_session_key(sk))
                        })
                        .collect();
                }
                Ok(None) => return Vec::new(),
                Err(_) => {}
            }
        }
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
    pub fn load_all_newest_by_peer(path: &Path) -> HashMap<String, ([u8; D2D_KEY_LEN], u32)> {
        if let Ok(_guard) = crate::util::lock_policy::lock_required(&D2D_STORE_IO_LOCK, "D2D 密钥事务") {
            match load_cached_validated_locked(path) {
                Ok(Some(store)) => {
                    let mut map: HashMap<String, ([u8; D2D_KEY_LEN], u32, i64)> = HashMap::new();
                    for rec in &store.records {
                        if rec.peer_did.as_ref() == store.local_did.as_ref() {
                            continue;
                        }
                        let entry = (
                            rec.shared_session_key,
                            rec.peer_key_index,
                            rec.updated_at_ms,
                        );
                        map.entry(rec.peer_did.to_string())
                            .and_modify(|existing| {
                                if rec.updated_at_ms > existing.2 {
                                    *existing = entry;
                                }
                            })
                            .or_insert(entry);
                    }
                    return map
                        .into_iter()
                        .map(|(k, (arr, pk_idx, _))| (k, (arr, pk_idx)))
                        .collect();
                }
                Ok(None) => return HashMap::new(),
                Err(_) => {}
            }
        }
        let mut map: HashMap<String, ([u8; D2D_KEY_LEN], u32, i64)> = HashMap::new();
        let Ok(bytes) = std::fs::read(path) else {
            return HashMap::new();
        };
        let Ok(file) = serde_json::from_slice::<D2dKeyStoreFile>(&bytes) else {
            return HashMap::new();
        };
        for rec in file.records.values() {
            if rec.peer_did == file.local_did {
                continue;
            }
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
        if let Ok(_guard) = crate::util::lock_policy::lock_required(&D2D_STORE_IO_LOCK, "D2D 密钥事务") {
            match load_cached_validated_locked(path) {
                Ok(Some(store)) => {
                    if peer_did == store.local_did.as_ref() {
                        return None;
                    }
                    let mut newest: Option<([u8; D2D_KEY_LEN], u32, i64)> = None;
                    for rec in &store.records {
                        if rec.peer_did.as_ref() != peer_did {
                            continue;
                        }
                        if newest
                            .as_ref()
                            .map_or(true, |(_, _, prev)| rec.updated_at_ms > *prev)
                        {
                            newest = Some((
                                rec.shared_session_key,
                                rec.peer_key_index,
                                rec.updated_at_ms,
                            ));
                        }
                    }
                    return newest.map(|(k, idx, _)| (k, idx));
                }
                Ok(None) => return None,
                Err(_) => {}
            }
        }
        let bytes = std::fs::read(path).ok()?;
        let file: D2dKeyStoreFile = serde_json::from_slice(&bytes).ok()?;
        if peer_did == file.local_did {
            return None;
        }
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
        let Ok(_guard) = crate::util::lock_policy::lock_required(&D2D_STORE_IO_LOCK, "D2D 密钥事务") else {
            return false;
        };
        let Ok(Some(current)) = load_cached_validated_locked(path) else {
            return false;
        };
        if peer_did == current.local_did.as_ref() {
            return false;
        }
        let mut template: Option<ValidatedD2dRecord> = None;
        for rec in &current.records {
            if rec.peer_did.as_ref() == peer_did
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
        rec.shared_session_key = key;
        rec.updated_at_ms = crate::util::clock::unix_ms_i64().max(1);
        rec.record_id = compute_record_id(peer_did, peer_key_index);

        let mut records = current.records.clone();
        match records.binary_search_by_key(&rec.record_id, |r| r.record_id) {
            Ok(idx) => records[idx] = rec,
            Err(idx) => records.insert(idx, rec),
        }
        let store = Self {
            path: path.to_path_buf(),
            store: Arc::new(ParsedD2dStore {
                version: current.version,
                account_uid: Arc::clone(&current.account_uid),
                local_did: Arc::clone(&current.local_did),
                records,
            }),
        };
        store.persist_locked().is_ok()
    }

    /// 加载本机身份对应的密钥上下文；本机自连记录以及证书信任已移除或轮换的记录
    /// 会在返回前被裁剪清理并落盘，使其不可用。
    pub fn load(
        path: impl Into<PathBuf>,
        identity: &DeviceIdentity,
        trusted_peers: &TrustedPeerStore,
    ) -> anyhow::Result<Self> {
        let path = path.into();
        let _guard = crate::util::lock_policy::lock_required(&D2D_STORE_IO_LOCK, "D2D 密钥事务")?;
        Self::load_locked(path, &identity.uid, &identity.did, trusted_peers)
    }

    /// 调用者持有存储事务锁，覆盖缓存命中校验、信任裁剪及可能的落盘。
    fn load_locked(
        path: PathBuf,
        account_uid: &str,
        local_did: &str,
        trusted_peers: &TrustedPeerStore,
    ) -> anyhow::Result<Self> {
        let store = load_cached_validated_locked(&path)?
            .unwrap_or_else(|| Arc::new(ParsedD2dStore::empty(account_uid, local_did)));
        validate_header_for_values(&store, account_uid, local_did)?;

        let has_stale = store
            .records
            .iter()
            .any(|record| !record_matches_trusted_peer(record, trusted_peers, local_did));
        if !has_stale {
            return Ok(Self { path, store });
        }

        let filtered: Vec<ValidatedD2dRecord> = store
            .records
            .iter()
            .filter(|record| record_matches_trusted_peer(record, trusted_peers, local_did))
            .cloned()
            .collect();
        let pruned_count = store.records.len().saturating_sub(filtered.len());
        let pruned = Self {
            path,
            store: Arc::new(ParsedD2dStore {
                version: store.version,
                account_uid: Arc::clone(&store.account_uid),
                local_did: Arc::clone(&store.local_did),
                records: filtered,
            }),
        };
        pruned
            .persist_locked()
            .context("prune stale Xiaomi D2D key records")?;
        tracing::warn!(pruned_count, "已自动清理失效或本机自连的 D2D 会话密钥记录");
        Ok(pruned)
    }

    #[cfg(target_os = "linux")]
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn len(&self) -> usize {
        self.store.records.len()
    }

    #[cfg(target_os = "linux")]
    pub fn is_empty(&self) -> bool {
        self.store.records.is_empty()
    }

    /// 仅在证书背书的 DeviceAuth 完成且目标非本机设备、存在于 `trusted_peers` 中时才保存共享会话密钥。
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
        if !peer.subject.matches_account(&self.store.account_uid) {
            bail!("authenticated Xiaomi D2D peer belongs to a different account");
        }
        if peer.subject.did == self.store.local_did.as_ref() {
            bail!("refusing to store a Xiaomi D2D key for the local device");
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

        // 每条握手持有自己的快照；提交前在同一事务门禁中刷新最新共享缓存，
        // 避免覆盖并发快速连接持久化的有效上下文。
        let _guard = crate::util::lock_policy::lock_required(&D2D_STORE_IO_LOCK, "D2D 密钥事务")?;
        let current = Self::load_locked(
            self.path.clone(),
            &self.store.account_uid,
            &self.store.local_did,
            trusted_peers,
        )?
        .store;
        let now_ms = crate::util::clock::unix_ms_i64().max(1);
        let record = ValidatedD2dRecord {
            record_id: compute_record_id(&peer.subject.did, peer_key_index),
            peer_uid: Arc::from(peer.subject.uid.as_str()),
            peer_did: Arc::from(peer.subject.did.as_str()),
            peer_device_type: peer.subject.device_type,
            peer_ability: peer.subject.ability,
            peer_public_key_sha256: Sha256::digest(&peer.public_key).into(),
            local_key_index,
            peer_key_index,
            shared_session_key,
            updated_at_ms: now_ms,
        };

        let mut records = current.records.clone();
        let update = match records.binary_search_by_key(&record.record_id, |r| r.record_id) {
            Ok(idx) if records[idx] == record => {
                self.store = current;
                return Ok(D2dKeyUpdate::Unchanged);
            }
            Ok(idx) => {
                records[idx] = record;
                D2dKeyUpdate::Replaced
            }
            Err(idx) => {
                records.insert(idx, record);
                D2dKeyUpdate::Inserted
            }
        };

        self.store = Arc::new(ParsedD2dStore {
            version: current.version,
            account_uid: Arc::clone(&current.account_uid),
            local_did: Arc::clone(&current.local_did),
            records,
        });
        // 不得自动清理证书仍有效的远端 D2D 上下文。HyperOS 即便已签发许多更新的上下文，
        // 仍可能无限期继续复用较早的对端密钥；若移除旧记录，对端不会因远端忘记密钥而
        // 回退到 DeviceAuth，从而造成永久性的快速连接死锁。
        self.persist_locked()?;
        Ok(update)
    }

    /// 返回仍与当前可信证书绑定的 D2D 记录。线上 `SyncInfo.device_key` 在已验证的
    /// HyperOS 行为中可能只是小型选择器，不等于 DeviceAuth 任一 u32 索引；
    /// 选择器和记录新旧仅用于排序，调用方仍须认证两个 AES-GCM 字段并拒绝多重匹配。
    /// 读取时直接比对 `TrustedPeerStore` 预计算的指纹，避免重复椭圆曲线运算。
    pub fn inbound_authentication_candidates(
        &self,
        advertised_selector: u32,
        trusted_peers: &TrustedPeerStore,
    ) -> Vec<StoredD2dKey> {
        let local_did = self.store.local_did.as_ref();
        let mut records: Vec<&ValidatedD2dRecord> = self
            .store
            .records
            .iter()
            .filter(|record| record_matches_trusted_peer(record, trusted_peers, local_did))
            .collect();
        records.sort_by(|a, b| {
            let a_matches = advertised_selector != 0
                && (a.peer_key_index == advertised_selector
                    || a.local_key_index == advertised_selector);
            let b_matches = advertised_selector != 0
                && (b.peer_key_index == advertised_selector
                    || b.local_key_index == advertised_selector);
            (!a_matches)
                .cmp(&(!b_matches))
                .then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
                .then_with(|| a.record_id.cmp(&b.record_id))
        });
        records
            .into_iter()
            .map(|record| StoredD2dKey {
                peer_did: record.peer_did.to_string(),
                local_key_index: record.local_key_index,
                peer_key_index: record.peer_key_index,
                keys: DirectionalD2dKeys::from_shared_session_key(record.shared_session_key),
            })
            .collect()
    }

    fn persist_locked(&self) -> anyhow::Result<()> {
        validate_header_for_values(&self.store, &self.store.account_uid, &self.store.local_did)?;
        if let Some(parent) = self.path.parent() {
            create_private_directory(parent)?;
        }
        let file = self.store.to_file();
        crate::util::atomic_file::write(&self.path, &serde_json::to_vec_pretty(&file)?)
            .context("commit Xiaomi D2D key store")?;
        match std::fs::metadata(&self.path) {
            Ok(meta) => cache_put(&self.path, file_stamp(&meta), Arc::clone(&self.store)),
            Err(_) => cache_remove(&self.path),
        }
        Ok(())
    }
}

fn validate_header_for_values(
    store: &ParsedD2dStore,
    account_uid: &str,
    local_did: &str,
) -> anyhow::Result<()> {
    if store.version != STORE_VERSION {
        bail!("unsupported Xiaomi D2D key store version {}", store.version);
    }
    if store.account_uid.as_ref() != account_uid {
        bail!("Xiaomi D2D key store belongs to a different account");
    }
    if store.local_did.as_ref() != local_did {
        bail!("Xiaomi D2D key store belongs to a different local device");
    }
    Ok(())
}

fn parse_validated_record(
    record_id_hex: &str,
    record: D2dKeyRecordFile,
    pool: &mut HashMap<String, Arc<str>>,
) -> anyhow::Result<ValidatedD2dRecord> {
    if record.peer_uid.is_empty() || record.peer_did.is_empty() || record.peer_device_type == 0 {
        bail!("Xiaomi D2D key record has an invalid peer identity");
    }
    if record.local_key_index == 0 || record.peer_key_index == 0 {
        bail!("Xiaomi D2D key record has a zero key index");
    }
    if record.updated_at_ms <= 0 {
        bail!("Xiaomi D2D key record has an invalid update time");
    }
    let expected_id = compute_record_id(&record.peer_did, record.peer_key_index);
    if record_id_hex != hex::encode(expected_id) {
        bail!("Xiaomi D2D key store has a mismatched record id");
    }
    let fingerprint_vec = BASE64
        .decode(&record.peer_public_key_sha256_b64)
        .context("decode Xiaomi D2D peer-key fingerprint")?;
    let peer_public_key_sha256: [u8; 32] = fingerprint_vec
        .try_into()
        .map_err(|_| anyhow::anyhow!("Xiaomi D2D peer-key fingerprint has invalid length"))?;
    let key_vec = BASE64
        .decode(&record.shared_session_key_b64)
        .context("decode Xiaomi D2D shared session key")?;
    let shared_session_key: [u8; D2D_KEY_LEN] = key_vec
        .try_into()
        .map_err(|_| anyhow::anyhow!("Xiaomi D2D shared session key has invalid length"))?;
    Ok(ValidatedD2dRecord {
        record_id: expected_id,
        peer_uid: intern_arc_str(pool, record.peer_uid),
        peer_did: intern_arc_str(pool, record.peer_did),
        peer_device_type: record.peer_device_type,
        peer_ability: record.peer_ability,
        peer_public_key_sha256,
        local_key_index: record.local_key_index,
        peer_key_index: record.peer_key_index,
        shared_session_key,
        updated_at_ms: record.updated_at_ms,
    })
}

fn record_matches_trusted_peer(
    record: &ValidatedD2dRecord,
    trusted_peers: &TrustedPeerStore,
    local_did: &str,
) -> bool {
    if record.peer_did.as_ref() == local_did {
        return false;
    }
    let Some(trusted) = trusted_peers.get(&record.peer_did) else {
        return false;
    };
    if trusted.uid != record.peer_uid.as_ref()
        || trusted.did != record.peer_did.as_ref()
        || trusted.device_type != record.peer_device_type
        || trusted.ability != record.peer_ability
    {
        return false;
    }
    trusted_peers.public_key_fingerprint(&record.peer_did) == Some(record.peer_public_key_sha256)
}

fn compute_record_id(peer_did: &str, peer_key_index: u32) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(peer_did.as_bytes());
    digest.update([0]);
    digest.update(peer_key_index.to_be_bytes());
    digest.finalize().into()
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{cert_enrol::local_test_identity::TestAuthority, x509::verify_xiaomi_leaf_at};

    fn verified_peer(identity: &DeviceIdentity) -> VerifiedXiaomiPeer {
        verify_xiaomi_leaf_at(
            &identity.leaf_certificate_der().unwrap(),
            &identity.level2_certificate_der().unwrap(),
            crate::util::clock::unix_seconds(),
        )
        .unwrap()
    }

    #[test]
    fn d2d_store_rejects_and_prunes_local_device_records() {
        let authority = TestAuthority::new();
        let (_, local) = authority.identity("fixture-account");
        let (_, remote) = authority.identity("fixture-account");
        let local_peer = verified_peer(&local);
        let remote_peer = verified_peer(&remote);
        let dir = std::env::temp_dir().join(format!("d2d-self-prune-{}", uuid::Uuid::new_v4()));
        let trusted_path = dir.join("trusted-peers.json");
        let d2d_path = dir.join("d2d-keys.json");

        let mut trusted = TrustedPeerStore::load(&trusted_path, &local).unwrap();
        trusted.record_account_pair(&remote_peer).unwrap();

        let mut store = D2dKeyStore::load(&d2d_path, &local, &trusted).unwrap();
        assert!(store
            .record_device_auth(&local_peer, 11, 12, [1; 32], &trusted)
            .is_err());
        store
            .record_device_auth(&remote_peer, 21, 22, [2; 32], &trusted)
            .unwrap();
        assert!(!D2dKeyStore::update_peer_key(&d2d_path, &local.did, [3; 32], 99, Some(98)));

        // 向磁盘文件手工注入本机自连记录，重新加载必须裁净并保留合法远端记录。
        let mut raw: D2dKeyStoreFile =
            serde_json::from_slice(&std::fs::read(&d2d_path).unwrap()).unwrap();
        let self_id = hex::encode(compute_record_id(&local.did, 77));
        raw.records.insert(
            self_id.clone(),
            D2dKeyRecordFile {
                peer_uid: local_peer.subject.uid.clone(),
                peer_did: local_peer.subject.did.clone(),
                peer_device_type: local_peer.subject.device_type,
                peer_ability: local_peer.subject.ability,
                peer_public_key_sha256_b64: BASE64.encode(Sha256::digest(local_peer.public_key)),
                local_key_index: 66,
                peer_key_index: 77,
                shared_session_key_b64: BASE64.encode([9; 32]),
                updated_at_ms: 1000,
            },
        );
        crate::util::atomic_file::write(&d2d_path, &serde_json::to_vec_pretty(&raw).unwrap())
            .unwrap();

        let healed = D2dKeyStore::load(&d2d_path, &local, &trusted).unwrap();
        assert_eq!(healed.len(), 1);
        let on_disk: D2dKeyStoreFile =
            serde_json::from_slice(&std::fs::read(&d2d_path).unwrap()).unwrap();
        assert!(!on_disk.records.contains_key(&self_id));
        assert_eq!(on_disk.records.len(), 1);
        assert!(D2dKeyStore::load_newest_for_peer(&d2d_path, &local.did).is_none());
        assert_eq!(
            D2dKeyStore::load_newest_for_peer(&d2d_path, &remote.did),
            Some(([2; 32], 22))
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn d2d_store_reuses_shared_cache_and_invalidates_on_write_and_external_replace() {
        let authority = TestAuthority::new();
        let (_, local) = authority.identity("fixture-account");
        let (_, remote) = authority.identity("fixture-account");
        let remote_peer = verified_peer(&remote);
        let dir = std::env::temp_dir().join(format!("d2d-cache-reuse-{}", uuid::Uuid::new_v4()));
        let trusted_path = dir.join("trusted-peers.json");
        let d2d_path = dir.join("d2d-keys.json");

        let mut trusted = TrustedPeerStore::load(&trusted_path, &local).unwrap();
        trusted.record_account_pair(&remote_peer).unwrap();
        let mut initial = D2dKeyStore::load(&d2d_path, &local, &trusted).unwrap();
        initial
            .record_device_auth(&remote_peer, 11, 22, [4; 32], &trusted)
            .unwrap();

        let first = D2dKeyStore::load(&d2d_path, &local, &trusted).unwrap();
        let second = D2dKeyStore::load(&d2d_path, &local, &trusted).unwrap();
        assert!(
            Arc::ptr_eq(&first.store, &second.store),
            "文件未变化时应复用同一份 Arc<ParsedD2dStore> 共享缓存"
        );

        assert!(D2dKeyStore::update_peer_key(
            &d2d_path,
            &remote.did,
            [5; 32],
            33,
            Some(44)
        ));
        let after_update = D2dKeyStore::load(&d2d_path, &local, &trusted).unwrap();
        assert!(!Arc::ptr_eq(&first.store, &after_update.store));
        assert_eq!(after_update.len(), 2);

        // 模拟外部进程直接覆写文件，指纹变化后应立即失效缓存并读取新记录。
        let mut external: D2dKeyStoreFile =
            serde_json::from_slice(&std::fs::read(&d2d_path).unwrap()).unwrap();
        let extra_id = hex::encode(compute_record_id(&remote.did, 105));
        external.records.insert(
            extra_id,
            D2dKeyRecordFile {
                peer_uid: remote_peer.subject.uid.clone(),
                peer_did: remote_peer.subject.did.clone(),
                peer_device_type: remote_peer.subject.device_type,
                peer_ability: remote_peer.subject.ability,
                peer_public_key_sha256_b64: BASE64.encode(Sha256::digest(remote_peer.public_key)),
                local_key_index: 104,
                peer_key_index: 105,
                shared_session_key_b64: BASE64.encode([6; 32]),
                updated_at_ms: i64::MAX - 1,
            },
        );
        crate::util::atomic_file::write(&d2d_path, &serde_json::to_vec_pretty(&external).unwrap())
            .unwrap();

        let after_external = D2dKeyStore::load(&d2d_path, &local, &trusted).unwrap();
        assert!(!Arc::ptr_eq(&after_update.store, &after_external.store));
        assert_eq!(after_external.len(), 3);
        assert_eq!(
            D2dKeyStore::load_newest_for_peer(&d2d_path, &remote.did),
            Some(([6; 32], 105))
        );

        let _ = std::fs::remove_dir_all(dir);
    }
}

