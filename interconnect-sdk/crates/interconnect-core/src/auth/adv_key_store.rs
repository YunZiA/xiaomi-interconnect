//! 按账号及本机身份隔离的 MessageCenter 广播密钥存储。
//!
//! 每个参与设备持有独立的 32 字节随机本地 `adv_key`。可信对端通过受保护的 `SyncFrame`
//! 交换获知该密钥并保存，用于解密该设备的 MessageCenter 广播；该密钥与 Auth/AccountPair
//! 会话密钥无关，且绝不由 UID/DID 数据派生。

use std::{
    collections::{hash_map::Entry, BTreeMap, HashMap},
    path::{Path, PathBuf},
};

use anyhow::{bail, Context};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    identity::{
        cert_enrol::DeviceIdentity,
        x509::{VerifiedXiaomiPeer, XiaomiCertificateSubject},
    },
};

pub const ADV_KEY_LEN: usize = 32;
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
    /// 旧文件没有证书公钥指纹；只能作为发现提示，不能直接用于业务认证。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    peer_public_key_sha256_base64: Option<String>,
    key_base64: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AdvKeyStoreFile {
    version: u32,
    account_uid: String,
    local_did: String,
    local_key_base64: String,
    /// 以列表存储，使重复 DID 在加载时可见并可被拒绝。
    remote_keys: Vec<StoredRemoteAdvKey>,
}

#[derive(Clone, PartialEq, Eq)]
struct RemoteAdvKey {
    uid: String,
    did: String,
    device_type: u32,
    ability: Option<u32>,
    peer_public_key_sha256: Option<[u8; 32]>,
    key: [u8; ADV_KEY_LEN],
}

#[derive(Clone)]
struct AdvKeyState {
    account_uid: String,
    local_did: String,
    local_key: [u8; ADV_KEY_LEN],
    remote_keys: BTreeMap<String, RemoteAdvKey>,
}


/// 单账号作用域的广播密钥只读短 ID 索引。
///
/// 刻意不实现 `Debug`，避免诊断日志泄露账号与设备标识。
pub struct AccountAdvKeyLookup {
    /// 4 字节短 ID 对应的远端 DID；`None` 表示该短 ID 存在冲突或无效记录，必须拒绝。
    entries: HashMap<[u8; 4], Option<String>>,
}

impl AccountAdvKeyLookup {
    fn from_file(file: &AdvKeyStoreFile, account_uid: &str) -> Option<Self> {
        if file.account_uid != account_uid {
            return None;
        }
        let mut entries: HashMap<[u8; 4], Option<String>> = HashMap::new();
        for entry in &file.remote_keys {
            let Ok(bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(&entry.did)
            else {
                continue;
            };
            if bytes.len() < 4 {
                continue;
            }
            let short_id = [bytes[0], bytes[1], bytes[2], bytes[3]];
            let valid = crate::device_type::supports_automatic_session_type(entry.device_type)
                && decode_key(&entry.key_base64, "remote").is_ok();
            match entries.entry(short_id) {
                Entry::Vacant(slot) => {
                    slot.insert(valid.then(|| entry.did.clone()));
                }
                Entry::Occupied(mut slot) => {
                    // 同一 4 字节短 ID 出现多次（无论合法或非法）一律置为冲突并拒绝。
                    slot.insert(None);
                }
            }
        }
        Some(Self { entries })
    }

    /// 按严格 8 位 ASCII 十六进制短 ID（不裁剪空白）查找唯一合法对端 DID。
    pub fn find_peer_did(&self, short_id: &str) -> Option<String> {
        let key = parse_strict_short_id_hex(short_id)?;
        self.entries.get(&key)?.clone()
    }
}

fn parse_strict_short_id_hex(short_id: &str) -> Option<[u8; 4]> {
    let bytes = short_id.as_bytes();
    if bytes.len() != 8 {
        return None;
    }
    let mut out = [0u8; 4];
    for (idx, pair) in bytes.chunks_exact(2).enumerate() {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out[idx] = ((hi << 4) | lo) as u8;
    }
    Some(out)
}

/// 持久化的小米广播密钥状态。
///
/// 本类型及其内部记录刻意省略 `Debug`，避免诊断输出泄露账号 ID、信任图与密钥字节。
pub struct AdvKeyStore {
    path: PathBuf,
    state: AdvKeyState,
}

impl AdvKeyStore {
    /// 一次读取并解析指定账号的 `adv-keys.json`，构建本轮可复用的短 ID 查找表。
    /// 读取失败、JSON 损坏或账号不匹配时返回 `None`。
    pub fn load_account_lookup(path: &Path, account_uid: &str) -> Option<AccountAdvKeyLookup> {
        let bytes = std::fs::read(path).ok()?;
        let file: AdvKeyStoreFile = serde_json::from_slice(&bytes).ok()?;
        AccountAdvKeyLookup::from_file(&file, account_uid)
    }

    /// 从指定 `adv-keys.json` 读取本机 32 字节广播密钥。
    pub fn read_local_key(path: &Path) -> Option<[u8; ADV_KEY_LEN]> {
        let bytes = std::fs::read(path).ok()?;
        let file: AdvKeyStoreFile = serde_json::from_slice(&bytes).ok()?;
        decode_key(&file.local_key_base64, "local").ok()
    }

    /// 按短 ID 寻找已有的自动建链提示；该查询不构成证书认证。
    pub fn find_peer_did_for_short_id(
        path: &Path,
        short_id: &str,
        account_uid: Option<&str>,
    ) -> Option<String> {
        let bytes = std::fs::read(path).ok()?;
        let file: AdvKeyStoreFile = serde_json::from_slice(&bytes).ok()?;
        find_peer_did_in_file(&file, short_id, account_uid)
    }
    /// 加载绑定至账号与本机设备的密钥存储；若存储不存在则立即生成密码学随机本地密钥并落盘。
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

#[cfg(target_os = "linux")]
    pub fn path(&self) -> &Path {
        &self.path
    }

#[cfg(target_os = "linux")]
    pub fn account_uid(&self) -> &str {
        &self.state.account_uid
    }

    pub fn local_key(&self) -> &[u8; ADV_KEY_LEN] {
        &self.state.local_key
    }

    /// 仅返回仍绑定当前可信证书的对端广播密钥，供入站消息认证使用。
    pub fn authenticated_remote_keys(&self, trusted: &super::peer_store::TrustedPeerStore) -> Vec<([u8; ADV_KEY_LEN], super::trusted_auth::TrustedPeerCredential)> {
        self.state.remote_keys.values().filter_map(|record| {
            let peer = trusted.get(&record.did)?;
            let fingerprint: [u8; 32] = Sha256::digest(peer.public_key_bytes().ok()?).into();
            (peer.uid == record.uid && peer.device_type == record.device_type && peer.ability == record.ability
                && record.peer_public_key_sha256 == Some(fingerprint))
                .then(|| (record.key, peer.clone()))
        }).collect()
    }

    /// 保存通过已完成认证的小米通道收到的远端密钥；绝不得传入发现元数据或未认证网络输入。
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
            peer_public_key_sha256: Some(Sha256::digest(peer.public_key).into()),
            key,
        };

        let update = match self.state.remote_keys.get(&next_entry.did) {
            None => AdvKeyUpdate::Inserted,
            Some(current) if current == &next_entry => AdvKeyUpdate::Unchanged,
            Some(current)
                if current.uid == next_entry.uid
                    && current.did == next_entry.did =>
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
    // 重新解析以复用证书主体组件与设备类型校验逻辑，同时不在错误中记录任何标识符。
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
            crate::identity::x509::xiaomi_pairwise_uid(&file.account_uid, &record.did)?;
        if record.uid == file.account_uid {
            // 早期版本持久化了原始账号 UID；外层账号作用域存储提供了足以安全升级的上下文。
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
            peer_public_key_sha256: record.peer_public_key_sha256_base64.as_deref()
                .map(|fingerprint| decode_key(fingerprint, "peer certificate fingerprint")).transpose()?,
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
                peer_public_key_sha256_base64: entry.peer_public_key_sha256.map(|fingerprint| BASE64.encode(fingerprint)),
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
    rand::rng().fill_bytes(&mut key);
    key
}

fn persist_state(path: &Path, state: &AdvKeyState) -> anyhow::Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        create_private_directory(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(&file_from_state(state))?;
    crate::util::atomic_file::write(path, &bytes).context("commit Xiaomi adv-key store")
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

fn find_peer_did_in_file(
    file: &AdvKeyStoreFile,
    short_id: &str,
    account_uid: Option<&str>,
) -> Option<String> {
    if let Some(uid) = account_uid {
        return AccountAdvKeyLookup::from_file(file, uid)?.find_peer_did(short_id);
    }
    let target = parse_strict_short_id_hex(short_id)?;
    for entry in &file.remote_keys {
        let Ok(bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(&entry.did) else {
            continue;
        };
        if bytes.len() >= 4 && bytes[..4] == target {
            return Some(entry.did.clone());
        }
    }
    None
}

#[cfg(test)]
mod scoped_peer_tests {
    use super::*;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    fn make_remote(did: String, device_type: u32, key_base64: String) -> StoredRemoteAdvKey {
        StoredRemoteAdvKey {
            uid: "fixture-uid".to_owned(),
            did,
            device_type,
            ability: None,
            peer_public_key_sha256_base64: None,
            key_base64,
        }
    }

    fn make_file(account_uid: &str, remote_keys: Vec<StoredRemoteAdvKey>) -> AdvKeyStoreFile {
        AdvKeyStoreFile {
            version: STORE_VERSION,
            account_uid: account_uid.to_owned(),
            local_did: "fixture-local-did".to_owned(),
            local_key_base64: BASE64.encode([1; 32]),
            remote_keys,
        }
    }

    #[test]
    fn known_short_id_requires_current_account_supported_type_and_valid_key() {
        let did = URL_SAFE_NO_PAD.encode([1, 2, 3, 4, 5, 6, 7, 8]);
        let mut file = make_file(
            "fictional-account-a",
            vec![make_remote(did.clone(), 2, BASE64.encode([7; 32]))],
        );
        assert_eq!(
            find_peer_did_in_file(&file, "01020304", Some("fictional-account-a")).as_deref(),
            Some(did.as_str())
        );
        assert!(find_peer_did_in_file(&file, "01020304", Some("fictional-account-b")).is_none());
        file.remote_keys[0].device_type = 4;
        assert_eq!(
            find_peer_did_in_file(&file, "01020304", Some("fictional-account-a")).as_deref(),
            Some(did.as_str())
        );
        file.remote_keys[0].device_type = 3;
        assert!(find_peer_did_in_file(&file, "01020304", Some("fictional-account-a")).is_none());
        file.remote_keys[0].device_type = 1;
        file.remote_keys[0].key_base64 = "invalid-key".to_owned();
        assert!(find_peer_did_in_file(&file, "01020304", Some("fictional-account-a")).is_none());
    }

    #[test]
    fn account_lookup_matches_file_scan_across_conflicts_validation_and_reload() {
        struct TempDir(PathBuf);
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = TempDir(
            std::env::temp_dir().join(format!("adv-key-lookup-test-{}", rand::random::<u64>())),
        );
        std::fs::create_dir_all(&dir.0).unwrap();
        let path = dir.0.join("adv-keys.json");
        let valid_key = BASE64.encode([9; 32]);
        let bad_key = "not-base64-key".to_owned();

        // 文件缺失时返回 None。
        assert!(AdvKeyStore::load_account_lookup(&path, "fixture-account").is_none());

        // JSON 损坏时返回 None。
        crate::util::atomic_file::write(&path, b"{broken json").unwrap();
        assert!(AdvKeyStore::load_account_lookup(&path, "fixture-account").is_none());

        let did_ok = URL_SAFE_NO_PAD.encode([0xFE, 0xED, 0x00, 0x01, 1, 2, 3, 4]);
        let did_bad_type = URL_SAFE_NO_PAD.encode([0xFE, 0xED, 0x00, 0x02, 1, 2, 3, 4]);
        let did_bad_key = URL_SAFE_NO_PAD.encode([0xFE, 0xED, 0x00, 0x03, 1, 2, 3, 4]);
        let did_dup_vv_1 = URL_SAFE_NO_PAD.encode([0xFE, 0xED, 0x00, 0x04, 1, 0, 0, 1]);
        let did_dup_vv_2 = URL_SAFE_NO_PAD.encode([0xFE, 0xED, 0x00, 0x04, 2, 0, 0, 2]);
        let did_dup_iv_1 = URL_SAFE_NO_PAD.encode([0xFE, 0xED, 0x00, 0x05, 1, 0, 0, 1]);
        let did_dup_iv_2 = URL_SAFE_NO_PAD.encode([0xFE, 0xED, 0x00, 0x05, 2, 0, 0, 2]);
        let did_dup_vi_1 = URL_SAFE_NO_PAD.encode([0xFE, 0xED, 0x00, 0x06, 1, 0, 0, 1]);
        let did_dup_vi_2 = URL_SAFE_NO_PAD.encode([0xFE, 0xED, 0x00, 0x06, 2, 0, 0, 2]);

        let file = make_file(
            "fixture-account",
            vec![
                make_remote(did_ok.clone(), 1, valid_key.clone()),
                make_remote(did_bad_type, 3, valid_key.clone()),
                make_remote(did_bad_key, 1, bad_key.clone()),
                // 合法 + 合法冲突
                make_remote(did_dup_vv_1, 1, valid_key.clone()),
                make_remote(did_dup_vv_2, 2, valid_key.clone()),
                // 非法 + 合法冲突
                make_remote(did_dup_iv_1, 3, valid_key.clone()),
                make_remote(did_dup_iv_2, 1, valid_key.clone()),
                // 合法 + 非法冲突
                make_remote(did_dup_vi_1, 1, valid_key.clone()),
                make_remote(did_dup_vi_2, 1, bad_key.clone()),
            ],
        );
        crate::util::atomic_file::write(&path, &serde_json::to_vec(&file).unwrap()).unwrap();

        // 账号不符返回 None。
        assert!(AdvKeyStore::load_account_lookup(&path, "other-account").is_none());

        let lookup = AdvKeyStore::load_account_lookup(&path, "fixture-account")
            .expect("匹配账号应成功加载查找表");

        // 逐项与 find_peer_did_in_file 对照，包含大小写与非法短 ID 格式（不 trim）。
        for short_id in [
            "FEED0001",
            "feed0001",
            " FEED0001 ",
            "FEED000",
            "FEED00012",
            "FEED000G",
            "FEED0002",
            "FEED0003",
            "FEED0004",
            "FEED0005",
            "FEED0006",
            "FEED9999",
        ] {
            assert_eq!(
                lookup.find_peer_did(short_id),
                find_peer_did_in_file(&file, short_id, Some("fixture-account")),
                "short_id={short_id} 结果应与单次扫描一致"
            );
        }
        assert_eq!(lookup.find_peer_did("FEED0001").as_deref(), Some(did_ok.as_str()));
        assert_eq!(lookup.find_peer_did("feed0001").as_deref(), Some(did_ok.as_str()));
        assert!(lookup.find_peer_did(" FEED0001 ").is_none());
        assert!(lookup.find_peer_did("FEED0002").is_none());
        assert!(lookup.find_peer_did("FEED0003").is_none());
        assert!(lookup.find_peer_did("FEED0004").is_none());
        assert!(lookup.find_peer_did("FEED0005").is_none());
        assert!(lookup.find_peer_did("FEED0006").is_none());

        // 更新文件后重新加载应反映最新凭据。
        let did_new = URL_SAFE_NO_PAD.encode([0xFE, 0xED, 0x00, 0x09, 9, 8, 7, 6]);
        let updated = make_file(
            "fixture-account",
            vec![make_remote(did_new.clone(), 4, valid_key)],
        );
        crate::util::atomic_file::write(&path, &serde_json::to_vec(&updated).unwrap()).unwrap();
        let reloaded = AdvKeyStore::load_account_lookup(&path, "fixture-account")
            .expect("更新后应成功重载");
        assert!(reloaded.find_peer_did("FEED0001").is_none());
        assert_eq!(reloaded.find_peer_did("FEED0009").as_deref(), Some(did_new.as_str()));
    }
}

fn protect_private_file(path: &Path) -> anyhow::Result<()> {
    #[cfg(not(unix))]
    let _ = path;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .context("protect Xiaomi adv-key store")?;
    }
    Ok(())
}

