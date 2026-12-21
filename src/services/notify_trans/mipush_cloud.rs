//! 小米云（`cn.interconnectapi.micloud.xiaomi.net`）+ MiPush（`cn.app.chat.xiaomi.net:5222`）
//! 云端通知中继客户端，用于适配 HyperOS 2 / OS3.1 手机。
//!
//! 在 OS3.1（`com.milink.service 17.2.x`）上，`NotificationHandler` 仍通过局域网 `notifi_trans`
//! 完成控制面握手（`exc_key` / `ack_key` / `sub` / `query`），但将加密后的通知正文
//! （`NotificationTransMessage.MessageContent`）发往小米云
//! （`mic/interconnect/v1/notification/trans/notify`），再经由 MiPush（`channel_id = 143442`）推送。

use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use base64::Engine;
use flate2::read::{GzDecoder, ZlibDecoder};
use rand::Rng;
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::Digest;

use super::{AesCrypto, NotificationMessage, NotifyTransService};
use crate::services::micloud::client::{
    aes_cbc_decrypt_pkcs7_with_iv, aes_cbc_encrypt_pkcs7_with_iv, micloud_decrypt_response,
    micloud_encrypt_param, micloud_gen_signature,
};

const MILINK_MIPUSH_APP_ID: &str = "2882303761517186436";
const MILINK_MIPUSH_APP_TOKEN: &str = "5431718646436";
const MILINK_PACKAGE_NAME: &str = "com.milink.service";
const MILINK_APP_VERSION: &str = "17.2.0.1.2601081906";
const MILINK_APP_VERSION_CODE: i32 = 170020001;
const XMSF_MIPUSH_APP_ID: &str = "1000271";
const XMSF_MIPUSH_APP_TOKEN: &str = "420100086271";
const XMSF_PACKAGE_NAME: &str = "com.xiaomi.xmsf";
const XMSF_APP_VERSION_CODE: &str = "60088";
const MIPUSH_SDK_VERSION_NAME: &str = "6_8_8-C";
const MIPUSH_SDK_VERSION_CODE: i32 = 60088;
const MIPUSH_AES_IV: [u8; 16] = [
    100, 23, 84, 114, 72, 0, 4, 97, 73, 97, 2, 52, 84, 102, 18, 32,
];

/// 来自 `com.xiaomi.push.service.c0`（`f21397a[29..157]`）的 1024 位 RSA 模数。
const XMPUSH_RSA_MODULUS: [u8; 128] = [
    0x93, 0xda, 0x8e, 0x1a, 0xb8, 0x4e, 0x10, 0x46, 0xa6, 0x71, 0xe2, 0x24, 0x55, 0xfd, 0xd5, 0x7b,
    0x3d, 0x9e, 0x04, 0xf0, 0x43, 0x13, 0xa6, 0xb7, 0xfb, 0xa7, 0x24, 0x2c, 0xe5, 0x3b, 0x85, 0x48,
    0xb7, 0xd0, 0x31, 0x0d, 0x10, 0x32, 0xe5, 0xae, 0x12, 0xe4, 0x54, 0x00, 0xd7, 0x10, 0x45, 0xd9,
    0x07, 0x52, 0x38, 0x4f, 0xdb, 0x28, 0x55, 0x6b, 0x62, 0x21, 0x7b, 0xde, 0xcf, 0x6f, 0xf5, 0x31,
    0x1c, 0x75, 0xb6, 0x72, 0x86, 0xe3, 0xac, 0x52, 0x16, 0x86, 0x2a, 0xd8, 0xb1, 0x12, 0x8c, 0xd6,
    0x65, 0xba, 0x2c, 0x0b, 0x3e, 0xcf, 0xfd, 0xea, 0xfe, 0x42, 0x5a, 0x8c, 0xb5, 0x9d, 0x22, 0x79,
    0x45, 0x0a, 0xaf, 0xc7, 0x59, 0xe9, 0xdc, 0xc4, 0xaf, 0x43, 0x8e, 0x0a, 0x4f, 0x64, 0x1d, 0x2f,
    0xe8, 0x6e, 0xbe, 0xf9, 0x57, 0x10, 0x83, 0xa5, 0xd5, 0x99, 0x43, 0xec, 0x29, 0x75, 0xdb, 0xf5,
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedMiPushState {
    pub user_id: String,
    pub token: String,
    pub ssecurity: String,
    #[serde(default)]
    pub reg_id: String,
    #[serde(default)]
    pub reg_secret: String,
    #[serde(default)]
    pub resource: String,
    #[serde(default)]
    pub xmsf_v2: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedPeerKeyEntry {
    pub key_b64: String,
    pub encryption_number: i32,
    #[serde(default)]
    pub prev_key_b64: String,
}

#[derive(Debug, Clone)]
struct MiCloudAuth {
    pub c_user_id: String,
    pub service_token: String,
    pub ssecurity: String,
}

static PENDING_CLOUD_PEERS: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));
static WORKER_STARTED: LazyLock<Mutex<bool>> = LazyLock::new(|| Mutex::new(false));
static SUBSCRIBED_CLOUD_PEERS: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

#[derive(Default)]
struct CloudAccountSession {
    generation: u64,
    user_id: Option<String>,
    data_dir: Option<PathBuf>,
    stream: Option<TcpStream>,
    service: std::sync::Weak<super::NotifyTransService>,
}

impl CloudAccountSession {
    fn is_current(&self, generation: u64) -> bool {
        self.generation == generation && self.user_id.is_some()
    }

    fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.user_id = None;
        self.data_dir = None;
        self.service = std::sync::Weak::new();
        if let Some(stream) = self.stream.take() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
}

static CLOUD_ACCOUNT_SESSION: LazyLock<Mutex<CloudAccountSession>> =
    LazyLock::new(|| Mutex::new(CloudAccountSession::default()));
// 投递可能需要拿通知服务的 peers 锁，不能持有会话状态锁执行投递。
static CLOUD_DELIVERY_GATE: Mutex<()> = Mutex::new(());

pub(crate) fn activate_account_session(data_dir: &Path, user_id: &str, service: &std::sync::Arc<super::NotifyTransService>) {
    let mut session = CLOUD_ACCOUNT_SESSION.lock().unwrap();
    if session.user_id.as_deref() != Some(user_id) || session.data_dir.as_deref() != Some(data_dir)
    {
        session.invalidate();
    }
    session.user_id = Some(user_id.to_string());
    session.data_dir = Some(data_dir.to_path_buf());
    session.service = std::sync::Arc::downgrade(service);
}

/// 使旧会话的所有回调立即失效，并关闭阻塞在读取上的长连接。
pub(crate) fn deactivate_account_session() {
    let _delivery = CLOUD_DELIVERY_GATE.lock().unwrap();
    let mut session = CLOUD_ACCOUNT_SESSION.lock().unwrap();
    session.invalidate();
}

pub(crate) fn clear_account_session(data_dir: &Path) {
    deactivate_account_session();
    PENDING_CLOUD_PEERS.lock().unwrap().clear();
    clear_subscribed_cloud_peers();
    for path in [
        mipush_state_path(data_dir),
        notify_trans_keys_path(data_dir),
    ] {
        if let Err(err) = std::fs::remove_file(path) {
            if err.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(%err, "清理云通知会话缓存失败");
            }
        }
    }
}

fn current_account_generation() -> Option<u64> {
    let session = CLOUD_ACCOUNT_SESSION.lock().unwrap();
    session.user_id.as_ref().map(|_| session.generation)
}

fn is_current_session(generation: u64) -> bool {
    CLOUD_ACCOUNT_SESSION.lock().unwrap().is_current(generation)
}

#[cfg(test)]
mod account_session_tests {
    use super::CloudAccountSession;

    #[test]
    fn logout_and_relogin_invalidate_old_worker_generation() {
        let mut session = CloudAccountSession::default();
        assert!(!session.is_current(0));
        session.user_id = Some("mock-account-a".into());
        session.data_dir = Some(std::path::PathBuf::from("fixture-a"));
        assert!(session.is_current(0));
        session.invalidate();
        assert!(session.data_dir.is_none());
        assert!(!session.is_current(0));
        session.user_id = Some("mock-account-b".into());
        assert!(!session.is_current(0));
        assert!(session.is_current(1));
    }
}

/// 判断当前是否允许运行云端 MiPush 通知流转（受总开关与通知流转开关控制）。
pub(super) fn is_cloud_relay_enabled() -> bool {
    let service = CLOUD_ACCOUNT_SESSION.lock().unwrap().service.upgrade();
    service.is_some_and(|service| service.is_relay_enabled())
}

/// 清空云端已订阅设备集合，使通知流转重新开启后能重新向云端注册订阅。
pub(super) fn clear_subscribed_cloud_peers() {
    SUBSCRIBED_CLOUD_PEERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

/// 请求将 `peer_device_id`（8 位十六进制短 ID，例如 `"A1B2C3D4"`）向小米云
/// （`mic/interconnect/v1/notification/trans/subscribe`）注册通知订阅，并在未启动时
/// 拉起后台 MiPush 长连接接收线程。
pub fn ensure_mipush_cloud_subscriber(peer_device_id: &str) {
    if !is_cloud_relay_enabled() {
        return;
    }
    let clean = peer_device_id
        .trim()
        .chars()
        .take(8)
        .collect::<String>()
        .to_ascii_uppercase();
    if clean.len() == 8 && clean.chars().all(|c| c.is_ascii_hexdigit()) {
        PENDING_CLOUD_PEERS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(clean);
    }
    let mut started = WORKER_STARTED.lock().unwrap_or_else(|e| e.into_inner());
    if !*started {
        *started = true;
        let _ = std::thread::Builder::new()
            .name("xiaomi-mipush-cloud".into())
            .spawn(mipush_cloud_worker_loop);
    }
}

fn mipush_state_path(data_dir: &Path) -> PathBuf {
    data_dir.join("xiaomi").join("mipush_state.json")
}

fn load_mipush_state(data_dir: &Path) -> Option<PersistedMiPushState> {
    let bytes = std::fs::read(mipush_state_path(data_dir)).ok()?;
    let state: PersistedMiPushState = serde_json::from_slice(&bytes).ok()?;
    if state.user_id.is_empty()
        || state.token.is_empty()
        || state.ssecurity.is_empty()
        || !state.xmsf_v2
        || state.resource.is_empty()
    {
        return None;
    }
    Some(state)
}

fn save_mipush_state(data_dir: &Path, state: &PersistedMiPushState, generation: u64) {
    let session = CLOUD_ACCOUNT_SESSION.lock().unwrap();
    if !session.is_current(generation) || session.data_dir.as_deref() != Some(data_dir) {
        return;
    }
    let path = mipush_state_path(data_dir);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec(state) {
        let _ = crate::host::atomic_file::write(&path, &bytes);
    }
}

fn notify_trans_keys_path(data_dir: &Path) -> PathBuf {
    data_dir.join("xiaomi").join("notify_trans_keys.json")
}

pub fn persist_peer_encryption_key(peer_id: &str, key: [u8; 32], encryption_number: i32) {
    let session = CLOUD_ACCOUNT_SESSION.lock().unwrap();
    let Some(data_dir) = session
        .data_dir
        .as_ref()
        .filter(|_| session.user_id.is_some())
    else {
        return;
    };
    let path = notify_trans_keys_path(data_dir);
    let mut map: BTreeMap<String, PersistedPeerKeyEntry> = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let norm = super::client::peer_key(peer_id);
    let new_b64 = base64::engine::general_purpose::STANDARD.encode(key);
    let prev_key_b64 = map
        .get(&norm)
        .map(|old| {
            if old.key_b64 != new_b64 && !old.key_b64.is_empty() {
                old.key_b64.clone()
            } else {
                old.prev_key_b64.clone()
            }
        })
        .unwrap_or_default();
    map.insert(
        norm,
        PersistedPeerKeyEntry {
            key_b64: new_b64,
            encryption_number,
            prev_key_b64,
        },
    );
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec_pretty(&map) {
        let _ = crate::host::atomic_file::write(&path, &bytes);
    }
}

pub fn load_persisted_peer_key_with_number(peer_id: &str) -> Option<([u8; 32], i32)> {
    let session = CLOUD_ACCOUNT_SESSION.lock().unwrap();
    let data_dir = session
        .data_dir
        .as_ref()
        .filter(|_| session.user_id.is_some())?;
    let path = notify_trans_keys_path(data_dir);
    let bytes = std::fs::read(&path).ok()?;
    let map = serde_json::from_slice::<BTreeMap<String, PersistedPeerKeyEntry>>(&bytes).ok()?;
    let norm = super::client::peer_key(peer_id);
    let entry = map.get(&norm)?;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(entry.key_b64.trim())
        .ok()?;
    let arr = <[u8; 32]>::try_from(raw.as_slice()).ok()?;
    Some((arr, entry.encryption_number))
}

pub fn load_persisted_peer_keys(peer_id: &str) -> Vec<[u8; 32]> {
    let session = CLOUD_ACCOUNT_SESSION.lock().unwrap();
    let Some(data_dir) = session
        .data_dir
        .as_ref()
        .filter(|_| session.user_id.is_some())
    else {
        return Vec::new();
    };
    let path = notify_trans_keys_path(data_dir);
    let Ok(bytes) = std::fs::read(&path) else {
        return Vec::new();
    };
    let Ok(map) = serde_json::from_slice::<BTreeMap<String, PersistedPeerKeyEntry>>(&bytes) else {
        return Vec::new();
    };
    let norm = super::client::peer_key(peer_id);
    let mut out = Vec::new();
    if let Some(entry) = map.get(&norm) {
        for b64 in [&entry.key_b64, &entry.prev_key_b64] {
            if !b64.trim().is_empty() {
                if let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) {
                    if let Ok(arr) = <[u8; 32]>::try_from(raw.as_slice()) {
                        if !out.contains(&arr) {
                            out.push(arr);
                        }
                    }
                }
            }
        }
    }
    for (id, entry) in &map {
        if id != &norm {
            for b64 in [&entry.key_b64, &entry.prev_key_b64] {
                if !b64.trim().is_empty() {
                    if let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) {
                        if let Ok(arr) = <[u8; 32]>::try_from(raw.as_slice()) {
                            if !out.contains(&arr) {
                                out.push(arr);
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

/// 1024 位大端无符号整数（内部按小端 limb 顺序存储 16 个 `u64`）。
#[derive(Clone, Copy, PartialEq, Eq)]
struct U1024([u64; 16]);

impl U1024 {
    fn from_be_bytes(bytes: &[u8; 128]) -> Self {
        let mut limbs = [0u64; 16];
        for i in 0..16 {
            let start = (15 - i) * 8;
            limbs[i] = u64::from_be_bytes(bytes[start..start + 8].try_into().unwrap());
        }
        Self(limbs)
    }

    fn to_be_bytes(self) -> [u8; 128] {
        let mut out = [0u8; 128];
        for i in 0..16 {
            let start = (15 - i) * 8;
            out[start..start + 8].copy_from_slice(&self.0[i].to_be_bytes());
        }
        out
    }

    fn ge(&self, other: &Self) -> bool {
        for i in (0..16).rev() {
            if self.0[i] != other.0[i] {
                return self.0[i] > other.0[i];
            }
        }
        true
    }

    fn sub_assign(&mut self, other: &Self) {
        let mut borrow = 0u64;
        for i in 0..16 {
            let (d1, b1) = self.0[i].overflowing_sub(other.0[i]);
            let (d2, b2) = d1.overflowing_sub(borrow);
            self.0[i] = d2;
            borrow = u64::from(b1 || b2);
        }
    }

    fn add_mod(&mut self, other: &Self, modulus: &Self) {
        let mut carry = 0u64;
        for i in 0..16 {
            let (s1, c1) = self.0[i].overflowing_add(other.0[i]);
            let (s2, c2) = s1.overflowing_add(carry);
            self.0[i] = s2;
            carry = u64::from(c1 || c2);
        }
        if carry != 0 || self.ge(modulus) {
            self.sub_assign(modulus);
        }
    }

    fn mul_mod(&self, other: &Self, modulus: &Self) -> Self {
        let mut res = Self([0u64; 16]);
        for i in (0..16).rev() {
            let word = other.0[i];
            for bit in (0..64).rev() {
                let mut doubled = res;
                doubled.add_mod(&res, modulus);
                res = doubled;
                if ((word >> bit) & 1) != 0 {
                    res.add_mod(self, modulus);
                }
            }
        }
        res
    }
}

fn rsa1024_encrypt_pkcs1v15(plaintext: &[u8]) -> String {
    let n = U1024::from_be_bytes(&XMPUSH_RSA_MODULUS);
    let chunk_size = 128 - 11;
    let mut out = Vec::with_capacity(((plaintext.len() / chunk_size) + 1) * 128);
    let mut rng = rand::rng();

    for chunk in plaintext.chunks(chunk_size) {
        let pad_len = 128 - 3 - chunk.len();
        let mut block = [0u8; 128];
        block[0] = 0x00;
        block[1] = 0x02;
        for b in &mut block[2..2 + pad_len] {
            let mut r = [0u8; 1];
            loop {
                rng.fill_bytes(&mut r);
                if r[0] != 0 {
                    *b = r[0];
                    break;
                }
            }
        }
        block[2 + pad_len] = 0x00;
        block[3 + pad_len..].copy_from_slice(chunk);

        let m = U1024::from_be_bytes(&block);
        // 公钥指数 e = 65537 = 2^16 + 1
        let mut acc = m;
        for _ in 0..16 {
            acc = acc.mul_mod(&acc, &n);
        }
        acc = acc.mul_mod(&m, &n);
        out.extend_from_slice(&acc.to_be_bytes());
    }
    base64::engine::general_purpose::STANDARD.encode(out)
}

fn rc4_crypt(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut s = [0u8; 256];
    for (i, slot) in s.iter_mut().enumerate() {
        *slot = i as u8;
    }
    let mut j = 0usize;
    for i in 0..256 {
        j = (j + usize::from(s[i]) + usize::from(key[i % key.len()])) & 0xff;
        s.swap(i, j);
    }
    let mut i = 0usize;
    j = 0;
    let mut out = Vec::with_capacity(data.len());
    for &b in data {
        i = (i + 1) & 0xff;
        j = (j + usize::from(s[i])) & 0xff;
        s.swap(i, j);
        let k = s[(usize::from(s[i]) + usize::from(s[j])) & 0xff];
        out.push(b ^ k);
    }
    out
}

fn adler32_checksum(data: &[u8]) -> u32 {
    const MOD_ADLER: u32 = 65521;
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in data {
        a = (a + u32::from(byte)) % MOD_ADLER;
        b = (b + a) % MOD_ADLER;
    }
    (b << 16) | a
}

// --- Slim 协议使用的 Protobuf 编解码辅助函数（`x1`、`b2`、`c2`、`z1`、`a2`）---

fn pb_varint(mut v: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(10);
    while v >= 0x80 {
        out.push(((v & 0x7f) as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
    out
}

fn pb_field_varint(tag: u32, val: u64) -> Vec<u8> {
    let mut out = pb_varint(u64::from(tag << 3));
    out.extend_from_slice(&pb_varint(val));
    out
}

fn pb_field_bytes(tag: u32, data: &[u8]) -> Vec<u8> {
    let mut out = pb_varint(u64::from((tag << 3) | 2));
    out.extend_from_slice(&pb_varint(data.len() as u64));
    out.extend_from_slice(data);
    out
}

fn pb_field_str(tag: u32, s: &str) -> Vec<u8> {
    pb_field_bytes(tag, s.as_bytes())
}

#[derive(Default)]
struct PbFields {
    varints: BTreeMap<u32, u64>,
    bytes: BTreeMap<u32, Vec<u8>>,
}

impl PbFields {
    fn get_str(&self, tag: u32) -> Option<String> {
        self.bytes
            .get(&tag)
            .map(|b| String::from_utf8_lossy(b).into_owned())
    }
}

fn pb_parse(data: &[u8]) -> anyhow::Result<PbFields> {
    let mut idx = 0usize;
    let mut out = PbFields::default();
    while idx < data.len() {
        let (tag_wire, next) = read_varint(data, idx)?;
        idx = next;
        let tag = (tag_wire >> 3) as u32;
        let wire = (tag_wire & 7) as u8;
        match wire {
            0 => {
                let (val, n) = read_varint(data, idx)?;
                idx = n;
                out.varints.insert(tag, val);
            }
            2 => {
                let (len, n) = read_varint(data, idx)?;
                idx = n;
                let end = idx.saturating_add(len as usize);
                if end > data.len() {
                    bail!("protobuf length out of bounds");
                }
                out.bytes.insert(tag, data[idx..end].to_vec());
                idx = end;
            }
            1 => idx = idx.saturating_add(8),
            5 => idx = idx.saturating_add(4),
            _ => bail!("unsupported protobuf wire type {wire}"),
        }
    }
    Ok(out)
}

fn read_varint(data: &[u8], mut idx: usize) -> anyhow::Result<(u64, usize)> {
    let mut val = 0u64;
    let mut shift = 0u32;
    loop {
        if idx >= data.len() || shift >= 64 {
            bail!("truncated varint");
        }
        let b = data[idx];
        idx += 1;
        val |= u64::from(b & 0x7f) << shift;
        if (b & 0x80) == 0 {
            return Ok((val, idx));
        }
        shift += 7;
    }
}

// --- Thrift BinaryProtocol 编解码辅助函数（`v5`、`z5`、`a6`、`c6`、`k5`、`l5`、`n5`、`p5`）---

const T_STOP: u8 = 0;
const T_BOOL: u8 = 2;
const T_BYTE: u8 = 3;
const T_DOUBLE: u8 = 4;
const T_I16: u8 = 6;
const T_I32: u8 = 8;
const T_I64: u8 = 10;
const T_STRING: u8 = 11;
const T_STRUCT: u8 = 12;
const T_MAP: u8 = 13;
const T_SET: u8 = 14;
const T_LIST: u8 = 15;

fn th_field(ftype: u8, fid: i16) -> [u8; 3] {
    let [hi, lo] = fid.to_be_bytes();
    [ftype, hi, lo]
}

fn th_bool(fid: i16, val: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(4);
    out.extend_from_slice(&th_field(T_BOOL, fid));
    out.push(u8::from(val));
    out
}

fn th_i16(fid: i16, val: i16) -> Vec<u8> {
    let mut out = Vec::with_capacity(5);
    out.extend_from_slice(&th_field(T_I16, fid));
    out.extend_from_slice(&val.to_be_bytes());
    out
}

fn th_i32(fid: i16, val: i32) -> Vec<u8> {
    let mut out = Vec::with_capacity(7);
    out.extend_from_slice(&th_field(T_I32, fid));
    out.extend_from_slice(&val.to_be_bytes());
    out
}

fn th_i64(fid: i16, val: i64) -> Vec<u8> {
    let mut out = Vec::with_capacity(11);
    out.extend_from_slice(&th_field(T_I64, fid));
    out.extend_from_slice(&val.to_be_bytes());
    out
}

fn th_bytes(fid: i16, bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(7 + bytes.len());
    out.extend_from_slice(&th_field(T_STRING, fid));
    out.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
    out.extend_from_slice(bytes);
    out
}

fn th_str(fid: i16, s: &str) -> Vec<u8> {
    th_bytes(fid, s.as_bytes())
}

fn th_struct(fid: i16, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&th_field(T_STRUCT, fid));
    out.extend_from_slice(body);
    out.push(T_STOP);
    out
}

#[derive(Debug, Clone)]
enum ThVal {
    Bool(bool),
    I32(i32),
    I64(i64),
    Bytes(Vec<u8>),
    Struct(BTreeMap<i16, ThVal>),
}

impl ThVal {
    fn as_i32(&self) -> Option<i32> {
        match self {
            Self::I32(v) => Some(*v),
            _ => None,
        }
    }

    fn as_i64(&self) -> Option<i64> {
        match self {
            Self::I64(v) => Some(*v),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(v) => Some(*v),
            _ => None,
        }
    }

    fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(v) => Some(v.as_slice()),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<String> {
        self.as_bytes()
            .map(|b| String::from_utf8_lossy(b).into_owned())
    }

    fn as_struct(&self) -> Option<&BTreeMap<i16, ThVal>> {
        match self {
            Self::Struct(m) => Some(m),
            _ => None,
        }
    }
}

fn th_skip(data: &[u8], mut idx: usize, ftype: u8) -> anyhow::Result<usize> {
    match ftype {
        T_BOOL | T_BYTE => Ok(idx + 1),
        T_I16 => Ok(idx + 2),
        T_I32 => Ok(idx + 4),
        T_I64 | T_DOUBLE => Ok(idx + 8),
        T_STRING => {
            if idx + 4 > data.len() {
                bail!("thrift string eof");
            }
            let len = i32::from_be_bytes(data[idx..idx + 4].try_into().unwrap()) as usize;
            Ok(idx + 4 + len)
        }
        T_STRUCT => loop {
            if idx >= data.len() {
                bail!("thrift struct eof");
            }
            let t = data[idx];
            idx += 1;
            if t == T_STOP {
                return Ok(idx);
            }
            idx += 2;
            idx = th_skip(data, idx, t)?;
        },
        T_MAP => {
            if idx + 6 > data.len() {
                bail!("thrift map eof");
            }
            let kt = data[idx];
            let vt = data[idx + 1];
            let sz = i32::from_be_bytes(data[idx + 2..idx + 6].try_into().unwrap()).max(0) as usize;
            idx += 6;
            for _ in 0..sz {
                idx = th_skip(data, idx, kt)?;
                idx = th_skip(data, idx, vt)?;
            }
            Ok(idx)
        }
        T_LIST | T_SET => {
            if idx + 5 > data.len() {
                bail!("thrift list eof");
            }
            let et = data[idx];
            let sz = i32::from_be_bytes(data[idx + 1..idx + 5].try_into().unwrap()).max(0) as usize;
            idx += 5;
            for _ in 0..sz {
                idx = th_skip(data, idx, et)?;
            }
            Ok(idx)
        }
        _ => bail!("unknown thrift field type {ftype}"),
    }
}

fn th_parse_struct(data: &[u8], mut idx: usize) -> anyhow::Result<(BTreeMap<i16, ThVal>, usize)> {
    let mut out = BTreeMap::new();
    while idx < data.len() {
        let ftype = data[idx];
        idx += 1;
        if ftype == T_STOP {
            break;
        }
        if idx + 2 > data.len() {
            bail!("thrift field header eof");
        }
        let fid = i16::from_be_bytes([data[idx], data[idx + 1]]);
        idx += 2;
        match ftype {
            T_BOOL => {
                if idx >= data.len() {
                    bail!("thrift bool eof");
                }
                out.insert(fid, ThVal::Bool(data[idx] != 0));
                idx += 1;
            }
            T_I32 => {
                if idx + 4 > data.len() {
                    bail!("thrift i32 eof");
                }
                let v = i32::from_be_bytes(data[idx..idx + 4].try_into().unwrap());
                out.insert(fid, ThVal::I32(v));
                idx += 4;
            }
            T_I64 => {
                if idx + 8 > data.len() {
                    bail!("thrift i64 eof");
                }
                let v = i64::from_be_bytes(data[idx..idx + 8].try_into().unwrap());
                out.insert(fid, ThVal::I64(v));
                idx += 8;
            }
            T_STRING => {
                if idx + 4 > data.len() {
                    bail!("thrift string len eof");
                }
                let len =
                    i32::from_be_bytes(data[idx..idx + 4].try_into().unwrap()).max(0) as usize;
                idx += 4;
                if idx + len > data.len() {
                    bail!("thrift string body eof");
                }
                out.insert(fid, ThVal::Bytes(data[idx..idx + len].to_vec()));
                idx += len;
            }
            T_STRUCT => {
                let (sub, next) = th_parse_struct(data, idx)?;
                out.insert(fid, ThVal::Struct(sub));
                idx = next;
            }
            T_MAP => {
                if idx + 6 > data.len() {
                    bail!("thrift map header eof");
                }
                let kt = data[idx];
                let vt = data[idx + 1];
                let sz =
                    i32::from_be_bytes(data[idx + 2..idx + 6].try_into().unwrap()).max(0) as usize;
                idx += 6;
                for _ in 0..sz {
                    idx = th_skip(data, idx, kt)?;
                    idx = th_skip(data, idx, vt)?;
                }
            }
            _ => {
                idx = th_skip(data, idx, ftype)?;
            }
        }
    }
    Ok((out, idx))
}

fn decompress_push_payload(data: &[u8]) -> Vec<u8> {
    if data.len() > 15 && &data[..4] == b"PUSH" {
        let comp_type = data[6];
        let body = &data[15..];
        if comp_type == 2 {
            let mut dec = GzDecoder::new(body);
            let mut out = Vec::new();
            if dec.read_to_end(&mut out).is_ok() {
                return out;
            }
        } else if comp_type == 1 {
            let mut dec = ZlibDecoder::new(body);
            let mut out = Vec::new();
            if dec.read_to_end(&mut out).is_ok() {
                return out;
            }
        }
    }
    data.to_vec()
}

fn build_slim_frame(
    header_pb: &[u8],
    payload: &[u8],
    session_key: Option<&[u8]>,
    blob_type: u16,
) -> Vec<u8> {
    let mut body = Vec::with_capacity(8 + header_pb.len() + payload.len());
    body.extend_from_slice(&blob_type.to_be_bytes());
    body.extend_from_slice(&(header_pb.len() as u16).to_be_bytes());
    body.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    body.extend_from_slice(header_pb);
    body.extend_from_slice(payload);

    if let Some(key) = session_key {
        body = rc4_crypt(key, &body);
    }

    let mut pkt = Vec::with_capacity(12 + body.len());
    pkt.extend_from_slice(&0xC2FEu16.to_be_bytes());
    pkt.extend_from_slice(&5u16.to_be_bytes());
    pkt.extend_from_slice(&(body.len() as u32).to_be_bytes());
    pkt.extend_from_slice(&body);
    let crc = adler32_checksum(&pkt);
    pkt.extend_from_slice(&crc.to_be_bytes());
    pkt
}

fn read_exact_or_timeout(stream: &mut TcpStream, buf: &mut [u8]) -> std::io::Result<()> {
    let mut total = 0;
    while total < buf.len() {
        match stream.read(&mut buf[total..]) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "server closed connection",
                ));
            }
            Ok(n) => total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn read_slim_frame(
    stream: &mut TcpStream,
    session_key: Option<&[u8]>,
) -> anyhow::Result<(u16, PbFields, Vec<u8>)> {
    let mut hdr = [0u8; 8];
    read_exact_or_timeout(stream, &mut hdr)?;
    let magic = u16::from_be_bytes([hdr[0], hdr[1]]);
    let ver = u16::from_be_bytes([hdr[2], hdr[3]]);
    let len = u32::from_be_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
    if magic != 0xC2FE || ver != 5 || len > 65536 {
        bail!("invalid Slim frame header magic={magic:#x} ver={ver} len={len}");
    }
    let mut body = vec![0u8; len];
    read_exact_or_timeout(stream, &mut body)?;
    let mut crc_buf = [0u8; 4];
    read_exact_or_timeout(stream, &mut crc_buf)?;
    let expected_crc = u32::from_be_bytes(crc_buf);

    let mut check_input = Vec::with_capacity(8 + len);
    check_input.extend_from_slice(&hdr);
    check_input.extend_from_slice(&body);
    if adler32_checksum(&check_input) != expected_crc {
        bail!("Slim frame Adler32 CRC mismatch");
    }
    if let Some(key) = session_key {
        body = rc4_crypt(key, &body);
    }
    if len < 8 {
        return Ok((0, PbFields::default(), Vec::new()));
    }
    let btype = u16::from_be_bytes([body[0], body[1]]);
    let hlen = u16::from_be_bytes([body[2], body[3]]) as usize;
    let plen = u32::from_be_bytes([body[4], body[5], body[6], body[7]]) as usize;
    if 8 + hlen + plen > body.len() {
        bail!("Slim inner frame lengths exceed body");
    }
    let h_pb = pb_parse(&body[8..8 + hlen])?;
    let p_bytes = body[8 + hlen..8 + hlen + plen].to_vec();
    Ok((btype, h_pb, p_bytes))
}

fn register_mipush_account_http(
    data_dir: &Path,
    short_hex: &str,
    generation: u64,
) -> anyhow::Result<PersistedMiPushState> {
    if let Some(existing) = load_mipush_state(data_dir) {
        return Ok(existing);
    }
    let devid_hash = hex::encode(Sha1::digest(format!("{short_hex}_xmsf_pc").as_bytes()));
    let payload = serde_json::json!({
        "appid": XMSF_MIPUSH_APP_ID,
        "apptoken": XMSF_MIPUSH_APP_TOKEN,
        "appversion": XMSF_APP_VERSION_CODE,
        "board": "fuxi",
        "brand": "Xiaomi",
        "devid": format!("g-{devid_hash}"),
        "model": "Xiaomi 13",
        "oaid_type": "0",
        "os": "15-OS2.0.100.0",
        "packagename": XMSF_PACKAGE_NAME,
        "ram": "12.0GB",
        "rom": "256.0GB",
        "sdkversion": MIPUSH_SDK_VERSION_CODE.to_string(),
        "space_id": "0",
    });
    let raw_json = serde_json::to_vec(&payload)?;
    let request_data = rsa1024_encrypt_pkcs1v15(&raw_json);

    let resp_json: serde_json::Value = crate::host::async_rt::block_on(async move {
        let client = crate::tls::client_builder()
            .timeout(Duration::from_secs(12))
            .build()?;
        let body = format!(
            "requestData={}&keyPairVer=1",
            urlencoding::encode(&request_data)
        );
        let resp = client
            .post("https://cn.register.xmpush.xiaomi.com/pass/v2/register/encrypt")
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(body)
            .send()
            .await?;
        let text = resp.text().await?;
        Ok::<serde_json::Value, anyhow::Error>(serde_json::from_str(&text)?)
    })?;

    if resp_json.get("code").and_then(|v| v.as_i64()) != Some(0) {
        bail!("xmpush /pass/v2/register/encrypt failed: {resp_json}");
    }
    let data = resp_json
        .get("data")
        .context("xmpush register response missing data")?;
    let state = PersistedMiPushState {
        user_id: data
            .get("userId")
            .and_then(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .unwrap_or_default(),
        token: data
            .get("token")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        ssecurity: data
            .get("ssecurity")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        reg_id: String::new(),
        reg_secret: String::new(),
        resource: format!("an{:06x}", rand::random::<u32>() & 0xffffff),
        xmsf_v2: true,
    };
    if state.user_id.is_empty() || state.token.is_empty() || state.ssecurity.is_empty() {
        bail!("xmpush register returned incomplete credentials");
    }
    save_mipush_state(data_dir, &state, generation);
    Ok(state)
}

fn acquire_micloud_auth(data_dir: &Path, generation: u64) -> anyhow::Result<MiCloudAuth> {
    let expected_user = {
        let session = CLOUD_ACCOUNT_SESSION.lock().unwrap();
        anyhow::ensure!(session.generation == generation, "云通知账号会话已变化");
        session.user_id.clone().context("云通知账号已退出")?
    };
    let config = crate::host::config::AppConfig::load_readonly(data_dir);
    let db_path = config.db_path();
    let db = crate::host::storage::Database::open(&db_path)?;
    let vault = crate::host::credential_vault::system_vault(&config.device_id);
    let stored = vault
        .load::<crate::continuity::identity::account::ServiceToken>(&db)?
        .context("no Xiaomi account credential in vault")?;
    anyhow::ensure!(stored.user_id == expected_user, "云通知账号会话已变化");
    let pass_token = stored
        .pass_token
        .as_deref()
        .filter(|s| !s.is_empty())
        .context("Xiaomi passToken unavailable in vault")?
        .to_string();
    let user_id = stored.user_id.clone();

    crate::host::async_rt::block_on(async move {
        let client = crate::tls::client_builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()?;
        let resp = client
            .get(
                "https://account.xiaomi.com/pass/serviceLogin?sid=micloud&_json=true&_locale=zh_CN",
            )
            .header(
                reqwest::header::USER_AGENT,
                "Dalvik/2.1.0 (Linux; U; Android 16; 2509FPN0BC Build/BP2A.250605.031.A3)",
            )
            .header(
                reqwest::header::COOKIE,
                format!("passToken={pass_token};userId={user_id}"),
            )
            .send()
            .await?;
        let text = resp.text().await?;
        let trimmed = text
            .trim()
            .strip_prefix("&&&START&&&")
            .unwrap_or(text.trim());
        let sl: serde_json::Value = serde_json::from_str(trimmed)?;
        let ssecurity = sl
            .get("ssecurity")
            .and_then(|v| v.as_str())
            .context("micloud serviceLogin missing ssecurity")?
            .to_string();
        let nonce = sl
            .get("nonce")
            .and_then(|v| {
                v.as_i64()
                    .map(|n| n.to_string())
                    .or_else(|| v.as_str().map(str::to_owned))
            })
            .context("micloud serviceLogin missing nonce")?;
        let location = sl
            .get("location")
            .and_then(|v| v.as_str())
            .context("micloud serviceLogin missing location")?;
        let mut c_user_id = sl
            .get("cUserId")
            .and_then(|v| v.as_str())
            .unwrap_or(&stored.c_user_id)
            .to_string();

        let sign_input = format!("nonce={nonce}&{ssecurity}");
        let client_sign =
            base64::engine::general_purpose::STANDARD.encode(Sha1::digest(sign_input.as_bytes()));
        let mut sts_url = reqwest::Url::parse(location)?;
        sts_url
            .query_pairs_mut()
            .append_pair("clientSign", &client_sign)
            .append_pair("_userIdNeedEncrypt", "true");

        let mut service_token = String::new();
        let mut cur_url = sts_url;
        for _ in 0..=4 {
            let sts_resp = client
                .get(cur_url.clone())
                .header(
                    reqwest::header::USER_AGENT,
                    "Dalvik/2.1.0 (Linux; U; Android 16; 2509FPN0BC Build/BP2A.250605.031.A3)",
                )
                .send()
                .await?;
            for val in sts_resp.headers().get_all(reqwest::header::SET_COOKIE) {
                if let Ok(raw) = val.to_str() {
                    let pair = raw.split(';').next().unwrap_or("").trim();
                    if let Some((k, v)) = pair.split_once('=') {
                        let k = k.trim();
                        let v = v.trim();
                        if (k == "serviceToken" || k == "micloud_serviceToken") && !v.is_empty() {
                            service_token = v.to_string();
                        } else if k == "cUserId" && !v.is_empty() && c_user_id.is_empty() {
                            c_user_id = v.to_string();
                        }
                    }
                }
            }
            if sts_resp.status().is_redirection() {
                if let Some(loc) = sts_resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                {
                    cur_url = cur_url.join(loc)?;
                    continue;
                }
            }
            break;
        }
        if service_token.is_empty() {
            bail!("failed to obtain micloud serviceToken from STS");
        }
        Ok(MiCloudAuth {
            c_user_id,
            service_token,
            ssecurity,
        })
    })
}

fn micloud_post(
    path: &str,
    params: &BTreeMap<&str, String>,
    auth: &MiCloudAuth,
) -> anyhow::Result<serde_json::Value> {
    let mut enc_map = BTreeMap::<String, String>::new();
    for (k, v) in params {
        let enc = micloud_encrypt_param(v, &auth.ssecurity)?;
        enc_map.insert((*k).to_string(), enc);
    }
    let sig = micloud_gen_signature("POST", &format!("/{path}"), &enc_map, &auth.ssecurity);
    enc_map.insert("signature".to_string(), sig);

    let form_body = enc_map
        .iter()
        .map(|(k, v)| format!("{}={}", urlencoding::encode(k), urlencoding::encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    let url = format!("https://cn.interconnectapi.micloud.xiaomi.net/{path}");
    let cookie = format!(
        "cUserId={}; serviceToken={}",
        auth.c_user_id, auth.service_token
    );

    let raw_resp = crate::host::async_rt::block_on(async move {
        let client = crate::tls::client_builder()
            .timeout(Duration::from_secs(12))
            .build()?;
        let resp = client
            .post(&url)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded; charset=utf-8",
            )
            .header(reqwest::header::COOKIE, cookie)
            .header(reqwest::header::ACCEPT_ENCODING, "application/json")
            .body(form_body)
            .send()
            .await?;
        Ok::<String, anyhow::Error>(resp.text().await?)
    })?;

    let plain = micloud_decrypt_response(&raw_resp, &auth.ssecurity)?;
    Ok(serde_json::from_str(&plain)?)
}

fn collect_target_peers(data_dir: &Path, local_short_id: &str) -> Vec<String> {
    let mut peers = PENDING_CLOUD_PEERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let uid = CLOUD_ACCOUNT_SESSION
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .user_id
        .clone();
    for id in crate::continuity::discovery::endpoint_cache::list_account_short_ids(
        data_dir,
        uid.as_deref(),
        local_short_id,
    ) {
        peers.insert(id);
    }
    peers.into_iter().collect()
}

fn register_and_subscribe_on_micloud(
    data_dir: &Path,
    local_short_id: &str,
    account_did: &str,
    reg_id: &str,
    peers: &[String],
    generation: u64,
) -> anyhow::Result<()> {
    let auth = acquire_micloud_auth(data_dir, generation)?;
    anyhow::ensure!(is_current_session(generation), "云通知账号会话已变化");
    let client_info = serde_json::json!({
        "spType": "0",
        "type": "0",
        "osVersion": "15",
        "appVersion": MILINK_APP_VERSION,
        "os": "xiaomi",
        "region": "China",
    })
    .to_string();

    let mut reg_params = BTreeMap::new();
    reg_params.insert("pushId", reg_id.to_string());
    reg_params.insert("deviceId", account_did.to_string());
    reg_params.insert("hcDid", local_short_id.to_string());
    reg_params.insert("registerDeviceType", "1".to_string());
    reg_params.insert("clientInfoStr", client_info);
    let reg_res = micloud_post("mic/interconnect/v1/push/register", &reg_params, &auth)?;
    println!("  push/register res={:?}", reg_res);
    tracing::info!(
        ?reg_res,
        "Registered MiPush regId with Xiaomi Cloud interconnect API"
    );
    let apps = NotifyTransService::default_subscription_app_list();
    let app_list = apps
        .iter()
        .filter_map(|app| app.get("packageName").and_then(serde_json::Value::as_str))
        .collect::<Vec<_>>()
        .join(",");

    for peer_id in peers {
        anyhow::ensure!(is_current_session(generation), "云通知账号会话已变化");
        let mut sub_params = BTreeMap::new();
        sub_params.insert("hcDid", local_short_id.to_string());
        sub_params.insert("targetHcDid", peer_id.clone());
        sub_params.insert("appIdList", app_list.clone());
        match micloud_post(
            "mic/interconnect/v1/notification/trans/subscribe",
            &sub_params,
            &auth,
        ) {
            Ok(sub_res) => {
                println!("  trans/subscribe ({peer_id}) res={:?}", sub_res);
                tracing::info!(
                    %peer_id,
                    ?sub_res,
                    "Subscribed to phone notifications on Xiaomi Cloud interconnect API"
                );
                if sub_res.get("code").and_then(|v| v.as_i64()) == Some(0) {
                    let session = CLOUD_ACCOUNT_SESSION.lock().unwrap();
                    if session.generation == generation && session.user_id.is_some() {
                        SUBSCRIBED_CLOUD_PEERS
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(peer_id.clone());
                    }
                }
            }
            Err(err) => {
                tracing::warn!(%peer_id, %err, "Failed to subscribe to phone notifications on Xiaomi Cloud");
            }
        }
    }
    Ok(())
}

fn build_ack_secmsg(
    user_id: &str,
    resource: &str,
    ssec_raw: &[u8],
    reg_sec_raw: &[u8; 16],
    app_id: &str,
    pkg_name: &str,
    msg_id: &str,
    msg_ts: i64,
    topic: &str,
    seq: u64,
) -> Vec<u8> {
    let mut p5 = Vec::new();
    p5.extend_from_slice(&th_str(3, msg_id));
    p5.extend_from_slice(&th_str(4, app_id));
    p5.extend_from_slice(&th_i64(5, msg_ts));
    if !topic.is_empty() {
        p5.extend_from_slice(&th_str(6, topic));
    }
    p5.extend_from_slice(&th_i16(15, 0));
    p5.push(T_STOP);

    let enc_p5 =
        aes_cbc_encrypt_pkcs7_with_iv(reg_sec_raw, &MIPUSH_AES_IV, &p5).unwrap_or_default();
    let mut n5 = Vec::new();
    n5.extend_from_slice(&th_i64(1, 5));
    n5.extend_from_slice(&th_str(2, user_id));
    n5.extend_from_slice(&th_str(3, "xiaomi.com"));
    n5.extend_from_slice(&th_str(4, resource));
    n5.extend_from_slice(&th_bool(5, false));

    let mut v5 = Vec::new();
    v5.extend_from_slice(&th_i32(1, 6)); // 对应 y4.AckMessage = 6
    v5.extend_from_slice(&th_bool(2, true));
    v5.extend_from_slice(&th_bool(3, true));
    v5.extend_from_slice(&th_bytes(4, &enc_p5));
    v5.extend_from_slice(&th_str(5, app_id));
    v5.extend_from_slice(&th_str(6, pkg_name));
    v5.extend_from_slice(&th_struct(7, &n5));
    v5.push(T_STOP);

    let blob_id = format!("Linux-ack-{seq}");
    let mut key = ssec_raw.to_vec();
    key.push(b'_');
    key.extend_from_slice(blob_id.as_bytes());
    let enc_v5 = rc4_crypt(&key, &v5);

    let mut x1 = Vec::new();
    x1.extend_from_slice(&pb_field_varint(1, 5));
    x1.extend_from_slice(&pb_field_varint(2, user_id.parse::<u64>().unwrap_or(0)));
    x1.extend_from_slice(&pb_field_str(3, "xiaomi.com"));
    x1.extend_from_slice(&pb_field_str(4, resource));
    x1.extend_from_slice(&pb_field_str(5, "SECMSG"));
    x1.extend_from_slice(&pb_field_str(6, "message"));
    x1.extend_from_slice(&pb_field_str(7, &blob_id));
    x1.extend_from_slice(&pb_field_varint(8, 1));
    x1.extend_from_slice(&pb_field_varint(9, 1));
    build_slim_frame(&x1, &enc_v5, None, 1)
}

fn run_single_mipush_session(data_dir: &Path, generation: u64) -> anyhow::Result<()> {
    let paths = crate::continuity::identity::bootstrap::BootstrapPaths::for_data_dir(data_dir);
    let profile = crate::continuity::identity::profile::LinuxDeviceProfile::load_or_create(
        &paths.profile,
        &crate::host::device_descriptor::hardware_identity_strings().into(),
    )?;
    let local_short_id = profile.device_id_short_hex();
    let identity =
        crate::continuity::identity::cert_enrol::DeviceIdentity::load(&paths.identity).ok();
    let account_did_raw = identity
        .map(|i| i.did)
        .unwrap_or_else(|| profile.did().to_string());
    let account_did = base64::engine::general_purpose::STANDARD_NO_PAD
        .encode(Sha1::digest(account_did_raw.as_bytes()));

    let mut acct = register_mipush_account_http(data_dir, &local_short_id, generation)?;
    anyhow::ensure!(is_current_session(generation), "云通知账号会话已变化");
    let ssec_raw = base64::engine::general_purpose::STANDARD
        .decode(&acct.ssecurity)
        .context("decode mipush ssecurity")?;

    let addr = ("cn.app.chat.xiaomi.net", 5222)
        .to_socket_addrs()?
        .next()
        .context("resolve cn.app.chat.xiaomi.net:5222")?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(10))?;
    {
        let mut session = CLOUD_ACCOUNT_SESSION.lock().unwrap();
        anyhow::ensure!(
            session.generation == generation && session.user_id.is_some(),
            "云通知账号会话已变化"
        );
        session.stream = Some(stream.try_clone()?);
    }
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(12)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let conn_sid = format!("lx{:06x}", rand::random::<u32>() & 0xffffff);
    let mut b2 = Vec::new();
    b2.extend_from_slice(&pb_field_varint(1, 106));
    b2.extend_from_slice(&pb_field_str(2, "Xiaomi 13"));
    b2.extend_from_slice(&pb_field_str(3, "15"));
    b2.extend_from_slice(&pb_field_str(4, &conn_sid));
    b2.extend_from_slice(&pb_field_varint(5, 48));
    b2.extend_from_slice(&pb_field_str(6, "cn.app.chat.xiaomi.net"));
    b2.extend_from_slice(&pb_field_str(7, ""));
    b2.extend_from_slice(&pb_field_str(8, "zh_CN"));
    b2.extend_from_slice(&pb_field_varint(10, 35));

    let mut x1_conn = Vec::new();
    x1_conn.extend_from_slice(&pb_field_varint(1, 0));
    x1_conn.extend_from_slice(&pb_field_str(3, "xiaomi.com"));
    x1_conn.extend_from_slice(&pb_field_str(5, "CONN"));
    x1_conn.extend_from_slice(&pb_field_str(7, "Linux-0"));
    x1_conn.extend_from_slice(&pb_field_varint(8, 1));
    x1_conn.extend_from_slice(&pb_field_varint(9, 0));

    stream.write_all(&build_slim_frame(&x1_conn, &b2, None, 2))?;
    stream.flush()?;

    let (_btype, _h_pb, conn_reply_bytes) = read_slim_frame(&mut stream, None)?;
    let c2 = pb_parse(&conn_reply_bytes)?;
    let challenge = c2
        .get_str(1)
        .filter(|s| !s.is_empty())
        .context("Slim CONN reply missing challenge")?;

    let mut half_concat = String::new();
    half_concat.push_str(&challenge[challenge.len() / 2..]);
    half_concat.push_str(&conn_sid[conn_sid.len() / 2..]);
    let session_key = rc4_crypt(challenge.as_bytes(), half_concat.as_bytes());

    let resource = if acct.resource.is_empty() {
        let r = format!("an{:06x}", rand::random::<u32>() & 0xffffff);
        acct.resource = r.clone();
        save_mipush_state(data_dir, &acct, generation);
        r
    } else {
        acct.resource.clone()
    };
    let from_jid = format!("{}@xiaomi.com/{resource}", acct.user_id);
    let bind_id = "Linux-1";
    let client_attrs = "sdk_ver:48,cpvn:6_8_8-C,cpvc:60088,country_code:CN,region:China,miui_vn:V816,miui_vc:816,android_ver:35,n_belong_to_app:true";
    let cloud_attrs = format!("appid:{XMSF_MIPUSH_APP_ID},locale:zh_CN,sync:1");

    let mut bind_map = BTreeMap::new();
    bind_map.insert("challenge", challenge.as_str());
    bind_map.insert("chid", "5");
    bind_map.insert("client_attrs", client_attrs);
    bind_map.insert("cloud_attrs", cloud_attrs.as_str());
    bind_map.insert("from", from_jid.as_str());
    bind_map.insert("id", bind_id);
    bind_map.insert("kick", "0");
    bind_map.insert("to", "xiaomi.com");
    bind_map.insert("token", acct.token.as_str());

    let mut sig_parts = Vec::with_capacity(bind_map.len() + 2);
    sig_parts.push("XMPUSH-PASS".to_string());
    for (k, v) in &bind_map {
        sig_parts.push(format!("{k}={v}"));
    }
    sig_parts.push(acct.ssecurity.clone());
    let bind_sig = base64::engine::general_purpose::STANDARD
        .encode(Sha1::digest(sig_parts.join("&").as_bytes()));

    let mut z1 = Vec::new();
    z1.extend_from_slice(&pb_field_str(1, &acct.token));
    z1.extend_from_slice(&pb_field_str(2, "0"));
    z1.extend_from_slice(&pb_field_str(3, "XMPUSH-PASS"));
    z1.extend_from_slice(&pb_field_str(4, client_attrs));
    z1.extend_from_slice(&pb_field_str(5, &cloud_attrs));
    z1.extend_from_slice(&pb_field_str(6, &bind_sig));

    let mut x1_bind = Vec::new();
    x1_bind.extend_from_slice(&pb_field_varint(1, 5));
    x1_bind.extend_from_slice(&pb_field_varint(
        2,
        acct.user_id.parse::<u64>().unwrap_or(0),
    ));
    x1_bind.extend_from_slice(&pb_field_str(3, "xiaomi.com"));
    x1_bind.extend_from_slice(&pb_field_str(4, &resource));
    x1_bind.extend_from_slice(&pb_field_str(5, "BIND"));
    x1_bind.extend_from_slice(&pb_field_str(7, bind_id));
    x1_bind.extend_from_slice(&pb_field_varint(8, 1));
    x1_bind.extend_from_slice(&pb_field_varint(9, 0));

    stream.write_all(&build_slim_frame(&x1_bind, &z1, Some(&session_key), 2))?;
    stream.flush()?;

    let (_btype, bind_h, bind_p) = read_slim_frame(&mut stream, Some(&session_key))?;
    if bind_h.get_str(5).as_deref() == Some("BIND") {
        let a2 = pb_parse(&bind_p)?;
        if a2.varints.get(&1).copied() != Some(1) {
            bail!("Slim BIND rejected: {:?}", a2.get_str(4));
        }
        tracing::info!("MiPush Slim XMPP channel bound (chid=5)");
    }

    if acct.reg_id.is_empty() || acct.reg_secret.is_empty() {
        let mut z5 = Vec::new();
        z5.extend_from_slice(&th_str(3, "Reg-1"));
        z5.extend_from_slice(&th_str(4, MILINK_MIPUSH_APP_ID));
        z5.extend_from_slice(&th_str(5, MILINK_APP_VERSION));
        z5.extend_from_slice(&th_str(6, MILINK_PACKAGE_NAME));
        z5.extend_from_slice(&th_str(7, MILINK_MIPUSH_APP_TOKEN));
        z5.extend_from_slice(&th_str(8, &local_short_id.to_ascii_lowercase()));
        z5.extend_from_slice(&th_str(12, MIPUSH_SDK_VERSION_NAME));
        z5.extend_from_slice(&th_i32(13, MIPUSH_SDK_VERSION_CODE));
        z5.extend_from_slice(&th_i32(14, MILINK_APP_VERSION_CODE));
        z5.extend_from_slice(&th_i32(20, 0));
        z5.push(T_STOP);

        let mut n5 = Vec::new();
        n5.extend_from_slice(&th_i64(1, 5));
        n5.extend_from_slice(&th_str(2, &acct.user_id));
        n5.extend_from_slice(&th_str(3, "xiaomi.com"));
        n5.extend_from_slice(&th_str(4, &resource));
        n5.extend_from_slice(&th_bool(5, false));

        let mut v5 = Vec::new();
        v5.extend_from_slice(&th_i32(1, 1)); // 对应 Registration = 1
        v5.extend_from_slice(&th_bool(2, false));
        v5.extend_from_slice(&th_bool(3, true));
        v5.extend_from_slice(&th_bytes(4, &z5));
        v5.extend_from_slice(&th_str(5, MILINK_MIPUSH_APP_ID));
        v5.extend_from_slice(&th_str(6, MILINK_PACKAGE_NAME));
        v5.extend_from_slice(&th_struct(7, &n5));
        v5.push(T_STOP);

        let sec_id = "Linux-2";
        let mut bkey = ssec_raw.clone();
        bkey.push(b'_');
        bkey.extend_from_slice(sec_id.as_bytes());
        let enc_v5 = rc4_crypt(&bkey, &v5);

        let mut x1_sec = Vec::new();
        x1_sec.extend_from_slice(&pb_field_varint(1, 5));
        x1_sec.extend_from_slice(&pb_field_varint(
            2,
            acct.user_id.parse::<u64>().unwrap_or(0),
        ));
        x1_sec.extend_from_slice(&pb_field_str(3, "xiaomi.com"));
        x1_sec.extend_from_slice(&pb_field_str(4, &resource));
        x1_sec.extend_from_slice(&pb_field_str(5, "SECMSG"));
        x1_sec.extend_from_slice(&pb_field_str(6, "message"));
        x1_sec.extend_from_slice(&pb_field_str(7, sec_id));
        x1_sec.extend_from_slice(&pb_field_varint(8, 1));
        x1_sec.extend_from_slice(&pb_field_varint(9, 1));

        stream.write_all(&build_slim_frame(&x1_sec, &enc_v5, Some(&session_key), 1))?;
        stream.flush()?;
    } else {
        let peers = collect_target_peers(data_dir, &local_short_id);
        let _ = register_and_subscribe_on_micloud(
            data_dir,
            &local_short_id,
            &account_did,
            &acct.reg_id,
            &peers,
            generation,
        );
    }

    let mut ping_seq = 10u64;
    let mut ack_seq = 1u64;
    let mut x1_ping = Vec::new();
    x1_ping.extend_from_slice(&pb_field_varint(1, 0));
    x1_ping.extend_from_slice(&pb_field_str(5, "PING"));
    x1_ping.extend_from_slice(&pb_field_str(7, &format!("ping-{ping_seq}")));
    let _ = stream.write_all(&build_slim_frame(&x1_ping, &[], Some(&session_key), 2));
    let _ = stream.flush();
    let mut last_sub_check = Instant::now();

    loop {
        if !is_current_session(generation) || !is_cloud_relay_enabled() {
            tracing::info!(
                "MiPush cloud notification session paused because notification relay is disabled"
            );
            return Ok(());
        }
        if !acct.reg_id.is_empty() && last_sub_check.elapsed() >= Duration::from_secs(6) {
            last_sub_check = Instant::now();
            let all_peers = collect_target_peers(data_dir, &local_short_id);
            let already = SUBSCRIBED_CLOUD_PEERS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let unsynced: Vec<String> = all_peers
                .into_iter()
                .filter(|p| !already.contains(p))
                .collect();
            if !unsynced.is_empty() {
                let _ = register_and_subscribe_on_micloud(
                    data_dir,
                    &local_short_id,
                    &account_did,
                    &acct.reg_id,
                    &unsynced,
                    generation,
                );
            }
        }

        match read_slim_frame(&mut stream, Some(&session_key)) {
            Ok((_btype, h_pb, p_bytes)) => {
                if !is_current_session(generation) {
                    return Ok(());
                }
                let cmd = h_pb.get_str(5).unwrap_or_default();
                let bid = h_pb.get_str(7).unwrap_or_default();
                let cipher = h_pb.varints.get(&9).copied().unwrap_or(0);

                tracing::info!(%cmd, %bid, cipher, len = p_bytes.len(), varints = ?h_pb.varints, bytes = ?h_pb.bytes, "Received Slim frame");
                if cmd == "PING" {
                    tracing::debug!(id = %bid, "Received Slim PING from server");
                } else if cmd == "CLOSE" || cmd == "KICK" {
                    bail!("Server sent Slim {cmd}: bid={bid}");
                } else if cmd == "SECMSG" {
                    let dec_p = if cipher == 1 {
                        let mut bkey = ssec_raw.clone();
                        bkey.push(b'_');
                        bkey.extend_from_slice(bid.as_bytes());
                        rc4_crypt(&bkey, &p_bytes)
                    } else {
                        p_bytes
                    };
                    let raw_v5 = decompress_push_payload(&dec_p);
                    let Ok((v5_in, _)) = th_parse_struct(&raw_v5, 0) else {
                        continue;
                    };
                    let action = v5_in.get(&1).and_then(ThVal::as_i32).unwrap_or(0);
                    let enc_act = v5_in.get(&2).and_then(ThVal::as_bool).unwrap_or(false);
                    let Some(push_bytes) = v5_in.get(&4).and_then(ThVal::as_bytes) else {
                        continue;
                    };

                    tracing::info!(
                        action,
                        enc_act,
                        payload_len = push_bytes.len(),
                        "Processing SECMSG push"
                    );
                    if action == 1 {
                        // RegistrationResult（a6 结构）
                        let plain_act = if enc_act {
                            let Ok(skey): Result<[u8; 16], _> = ssec_raw.as_slice().try_into()
                            else {
                                continue;
                            };
                            let Ok(p) =
                                aes_cbc_decrypt_pkcs7_with_iv(&skey, &MIPUSH_AES_IV, push_bytes)
                            else {
                                continue;
                            };
                            p
                        } else {
                            push_bytes.to_vec()
                        };
                        if let Ok((a6, _)) = th_parse_struct(&plain_act, 0) {
                            let err_code = a6.get(&6).and_then(ThVal::as_i64).unwrap_or(-1);
                            let reg_id = a6.get(&8).and_then(ThVal::as_str).unwrap_or_default();
                            let reg_secret = a6.get(&9).and_then(ThVal::as_str).unwrap_or_default();
                            if err_code == 0 && !reg_id.is_empty() && !reg_secret.is_empty() {
                                acct.reg_id = reg_id;
                                acct.reg_secret = reg_secret;
                                save_mipush_state(data_dir, &acct, generation);
                                tracing::info!(
                                    "MiPush Registration succeeded; syncing with Xiaomi Cloud"
                                );
                                let peers = collect_target_peers(data_dir, &local_short_id);
                                let _ = register_and_subscribe_on_micloud(
                                    data_dir,
                                    &local_short_id,
                                    &account_did,
                                    &acct.reg_id,
                                    &peers,
                                    generation,
                                );
                            }
                        }
                    } else if action == 5 || action == 9 {
                        // SendMessage（5）或 Notification（9）
                        let Ok(reg_sec_vec) =
                            base64::engine::general_purpose::STANDARD.decode(&acct.reg_secret)
                        else {
                            continue;
                        };
                        let Ok(reg_sec_key): Result<[u8; 16], _> =
                            reg_sec_vec.as_slice().try_into()
                        else {
                            continue;
                        };
                        let plain_act = if enc_act {
                            let Ok(p) = aes_cbc_decrypt_pkcs7_with_iv(
                                &reg_sec_key,
                                &MIPUSH_AES_IV,
                                push_bytes,
                            ) else {
                                continue;
                            };
                            p
                        } else {
                            push_bytes.to_vec()
                        };
                        let Ok((inner, _)) = th_parse_struct(&plain_act, 0) else {
                            continue;
                        };
                        // 从 v5 字段 8 提取 metaInfo 以构造 AckMessage 确认包
                        if let Some(meta) = v5_in.get(&8).and_then(ThVal::as_struct) {
                            let meta_id = meta.get(&1).and_then(ThVal::as_str).unwrap_or(bid);
                            let meta_ts = meta.get(&2).and_then(ThVal::as_i64).unwrap_or(0);
                            let meta_topic =
                                meta.get(&3).and_then(ThVal::as_str).unwrap_or_default();
                            ack_seq += 1;
                            let mut ack_pkt = build_ack_secmsg(
                                &acct.user_id,
                                &resource,
                                &ssec_raw,
                                &reg_sec_key,
                                MILINK_MIPUSH_APP_ID,
                                MILINK_PACKAGE_NAME,
                                &meta_id,
                                meta_ts,
                                &meta_topic,
                                ack_seq,
                            );
                            // 使用 session_key 重新封装外层 Slim 帧
                            let hlen = u16::from_be_bytes([ack_pkt[10], ack_pkt[11]]) as usize;
                            let plen = u32::from_be_bytes([
                                ack_pkt[12],
                                ack_pkt[13],
                                ack_pkt[14],
                                ack_pkt[15],
                            ]) as usize;
                            let h_slice = ack_pkt[16..16 + hlen].to_vec();
                            let p_slice = ack_pkt[16 + hlen..16 + hlen + plen].to_vec();
                            ack_pkt = build_slim_frame(&h_slice, &p_slice, Some(&session_key), 1);
                            let _ = stream.write_all(&ack_pkt);
                            let _ = stream.flush();
                        }

                        if let Some(k5) = inner.get(&8).and_then(ThVal::as_struct) {
                            if let Some(payload_str) = k5.get(&4).and_then(ThVal::as_str) {
                                tracing::info!(
                                    len = payload_str.len(),
                                    "Received cloud notification payload over MiPush"
                                );
                                let _delivery = CLOUD_DELIVERY_GATE.lock().unwrap();
                                if is_current_session(generation) {
                                    let service = CLOUD_ACCOUNT_SESSION.lock().unwrap().service.upgrade();
                                    if let Some(service) = service {
                                        service.deliver_cloud_notification(&payload_str);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Err(err) => {
                let is_timeout = err.downcast_ref::<std::io::Error>().is_some_and(|e| {
                    matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    )
                }) || err.to_string().contains("timed out")
                    || err.to_string().contains("WouldBlock");
                if is_timeout {
                    if !is_current_session(generation) || !is_cloud_relay_enabled() {
                        return Ok(());
                    }
                    ping_seq += 1;
                    let mut x1_ping = Vec::new();
                    x1_ping.extend_from_slice(&pb_field_varint(1, 0));
                    x1_ping.extend_from_slice(&pb_field_str(5, "PING"));
                    x1_ping.extend_from_slice(&pb_field_str(7, &format!("ping-{ping_seq}")));
                    stream.write_all(&build_slim_frame(&x1_ping, &[], Some(&session_key), 2))?;
                    stream.flush()?;
                    continue;
                }
                return Err(err);
            }
        }
    }
}

fn mipush_cloud_worker_loop() {
    loop {
        if !is_cloud_relay_enabled() {
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }
        let context = {
            let session = CLOUD_ACCOUNT_SESSION.lock().unwrap();
            session
                .data_dir
                .clone()
                .filter(|_| session.user_id.is_some())
                .map(|dir| (dir, session.generation))
        };
        let Some((data_dir, generation)) = context else {
            std::thread::sleep(Duration::from_secs(1));
            continue;
        };
        if let Err(err) = run_single_mipush_session(&data_dir, generation) {
            tracing::warn!(%err, "MiPush cloud notification session ended; reconnecting in 5s");
        }
        {
            let mut session = CLOUD_ACCOUNT_SESSION.lock().unwrap();
            if session.generation == generation {
                session.stream = None;
            }
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

impl NotifyTransService {
    /// 解密并投递经由小米云 / MiPush 通道（`channel_id = "143442"`）收到的
    /// `NotificationTransMessage.MessageContent` JSON 载荷。
    pub fn deliver_cloud_notification(&self, payload_json: &str) {
        if !self.is_relay_enabled() {
            return;
        }
        let Ok(outer) = serde_json::from_str::<serde_json::Value>(payload_json) else {
            tracing::warn!("MiPush notification payload is not valid JSON");
            return;
        };
        let Some(plain_msg) = outer.get("plainMessage") else {
            return;
        };
        let Some(enc_b64) = outer.get("encryptedMessage").and_then(|v| v.as_str()) else {
            return;
        };
        let sender_id = plain_msg
            .get("senderDeviceId")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .trim()
            .to_ascii_uppercase();
        let device_name = plain_msg
            .get("deviceName")
            .and_then(|v| v.as_str())
            .unwrap_or(&sender_id)
            .to_string();
        let enc_number = plain_msg
            .get("encryptionNumber")
            .and_then(|v| v.as_i64())
            .map(|n| n as i32);

        let Ok(cipher_bytes) = base64::engine::general_purpose::STANDARD.decode(enc_b64.trim())
        else {
            tracing::warn!("MiPush encryptedMessage is not valid Base64");
            return;
        };

        let candidates = self.candidate_keys(&sender_id, enc_number);
        let mut decrypted_msg: Option<NotificationMessage> = None;
        for key in candidates {
            if let Ok(pt) = AesCrypto::aes_gcm_decrypt(&cipher_bytes, &key) {
                if let Ok(mut msg) = serde_json::from_slice::<NotificationMessage>(&pt) {
                    if msg.device_name.trim().is_empty() {
                        msg.device_name = device_name.clone();
                    }
                    if msg.sender_device_id.trim().is_empty() {
                        msg.sender_device_id = sender_id.clone();
                    }
                    decrypted_msg = Some(msg);
                    break;
                }
            }
        }

        let Some(message) = decrypted_msg else {
            tracing::warn!(
                %sender_id,
                ?enc_number,
                "Failed to decrypt MiPush cloud notification with any known key"
            );
            return;
        };

        let peer_label = if !sender_id.is_empty() {
            sender_id.as_str()
        } else {
            device_name.as_str()
        };
        self.publish_notification(peer_label, &message);
    }
}
