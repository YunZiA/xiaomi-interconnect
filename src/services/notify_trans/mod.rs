//! `notifi_trans` MessageCenter topic — cross-device notification forwarding.
//!
//! Mirrors `com.xiaomi.dist.notification.trans`:
//! * Named dynamic topic `notifi_trans` published with
//!   `MessageOptionsV3{dstDeviceList=[device], sendType}` and
//!   `MessageDataV2{extendData=UTF-8 JSON}`.
//! * Payload is a Gson `MessageEntity{className, methodName, data}`.
//! * Server side (`NotifTransSvcMessage.handleOnServerSubscribe`) handles
//!   `exc_key`, `handle`, `ack_key`, `un_sub`, `sub`, `query`; `post`
//!   (`noti_post`) delivers a `NotificationMessage`.
//! * Replies:
//!   - `sub_callback` / `un_sub_callback` / `query_callback`:
//!     `methodName="result"`, `data={code, result:[…]}`.
//!   - `key_callback` success: `methodName="success"`,
//!     `data={result:{encryptionKey, encryptionNumber}}`; failure:
//!     `methodName="error"`, `data={code, error}`.
//!   - `handle`, `ack_key` and `trans` are fire-and-forget.
//!
//! Key exchange (`exc_key` → `key_callback`) provisions a symmetric key that
//! protects forwarded notification contents (`AesCrypto`: AES-256-GCM with
//! 12-byte IV + ciphertext + 16-byte tag, Base64-encoded). Keys stay pending
//! until confirmed by `ack_key` with matching `encryptionNumber`.

mod client;
mod delivery;
pub use client::{ClientPhase, ClientRouteGuard, ClientStatus};
pub mod mipush_cloud;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::services::{service_mask, InterconnectService};

/// MessageCenter topic name (`NotifTransConstants.TOPIC`).
pub const TOPIC: &str = "notifi_trans";

/// Result codes from `NotificationTransServiceImpl.java:30-37` and
/// `SubscriptionManager.java:33-34`.
pub const RESULT_FAIL: i32 = 0;
pub const RESULT_SUCCESS: i32 = 1;
pub const CODE_SWITCH_OFF: i32 = -1;
pub const CODE_NO_PERMISSION: i32 = -2;
pub const CODE_NO_ENCRYPTION_KEY: i32 = -3;

/// `NotifTransConstants` method/class/parameter names.
pub mod constants {
    pub const METHOD_SUB: &str = "sub";
    pub const METHOD_UN_SUB: &str = "un_sub";
    pub const METHOD_QUERY: &str = "query";
    pub const METHOD_HANDLE: &str = "handle";
    pub const METHOD_TRANS: &str = "trans";
    pub const METHOD_EXC_KEY: &str = "exc_key";
    pub const METHOD_ACK_KEY: &str = "ack_key";
    pub const METHOD_RESULT: &str = "result";
    /// `key_callback` success uses `methodName="success"`.
    pub const METHOD_SUCCESS: &str = "success";
    /// `key_callback` failure uses `methodName="error"`.
    pub const METHOD_ERROR: &str = "error";

    pub const CLASS_TRANS: &str = "noti_trans";
    pub const CLASS_POST: &str = "noti_post";
    pub const CLASS_KEY_CALLBACK: &str = "key_callback";
    pub const CLASS_QUERY_CALLBACK: &str = "query_callback";
    pub const CLASS_SUB_CALLBACK: &str = "sub_callback";
    pub const CLASS_UN_SUB_CALLBACK: &str = "un_sub_callback";

    pub const PARAM_APP_LIST: &str = "app_list";
    pub const PARAM_ENC_NUMBER: &str = "enc_number";
    pub const PARAM_MESSAGE: &str = "message";
    pub const PARAM_CODE: &str = "code";
    pub const PARAM_RESULT: &str = "result";
}

/// Gson `MessageEntity` — `@Expose` field names are the JSON keys.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MessageEntity {
    #[serde(rename = "className")]
    pub class_name: String,
    #[serde(rename = "methodName")]
    pub method_name: String,
    #[serde(rename = "data", skip_serializing_if = "Option::is_none")]
    pub data: Option<HashMap<String, serde_json::Value>>,
}

impl MessageEntity {
    pub fn new(class_name: impl Into<String>, method_name: impl Into<String>) -> Self {
        Self {
            class_name: class_name.into(),
            method_name: method_name.into(),
            data: None,
        }
    }

    pub fn put(&mut self, key: impl Into<String>, value: serde_json::Value) {
        self.data.get_or_insert_with(HashMap::new).insert(key.into(), value);
    }

    pub fn get(&self, key: &str) -> Option<&serde_json::Value> {
        self.data.as_ref().and_then(|data| data.get(key))
    }

    pub fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    pub fn decode(bytes: &[u8]) -> anyhow::Result<Self> {
        Ok(serde_json::from_slice(bytes)?)
    }

    /// `getAppList`: `app_list` carries `SubscriptionAppInfo` objects
    /// (`{packageName, firstInstallTime}`). Older senders may still send bare
    /// package strings, which are accepted.
    pub fn app_list(&self) -> Vec<SubscriptionAppInfo> {
        self.get(constants::PARAM_APP_LIST)
            .and_then(|value| value.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| match item {
                        serde_json::Value::String(name) => Some(SubscriptionAppInfo {
                            package_name: name.clone(),
                            first_install_time: 0,
                        }),
                        serde_json::Value::Object(_) => {
                            serde_json::from_value::<SubscriptionAppInfo>(item.clone()).ok()
                        }
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn enc_number(&self) -> Option<i32> {
        self.get(constants::PARAM_ENC_NUMBER)
            .and_then(|value| value.as_i64())
            .and_then(|value| i32::try_from(value).ok())
    }

    /// `data.message` parsed as a `NotificationMessage`.
    pub fn notification(&self) -> Option<NotificationMessage> {
        self.get(constants::PARAM_MESSAGE)
            .and_then(|value| serde_json::from_value(value.clone()).ok())
    }
}

/// `DeviceSubInfo.SubscriptionAppInfo`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionAppInfo {
    #[serde(rename = "packageName", default)]
    pub package_name: String,
    #[serde(rename = "firstInstallTime", default)]
    pub first_install_time: i64,
}

/// `SubscriptionResult` — per-app reply inside `sub_callback.result`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionResult {
    #[serde(rename = "appInfo")]
    pub app_info: SubscriptionAppInfo,
    #[serde(rename = "resultCode", default)]
    pub result_code: i32,
    #[serde(rename = "reason", default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

/// `EncryptionInfo` — `key_callback` success payload.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncryptionInfo {
    #[serde(rename = "encryptionKey")]
    pub encryption_key: String,
    #[serde(rename = "encryptionNumber")]
    pub encryption_number: i32,
}

/// `NotificationMessage` — payload of `trans` / `handle`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationMessage {
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub content: String,
    #[serde(rename = "deviceName", default)]
    pub device_name: String,
    #[serde(rename = "focusParam", default)]
    pub focus_param: String,
    #[serde(rename = "messageNumber", default)]
    pub message_number: i32,
    #[serde(rename = "notificationId", default)]
    pub notification_id: i32,
    #[serde(rename = "notificationKey", default)]
    pub notification_key: String,
    #[serde(rename = "packageName", default)]
    pub package_name: String,
    #[serde(rename = "senderDeviceId", default)]
    pub sender_device_id: String,
    #[serde(rename = "targetDeviceId", default)]
    pub target_device_id: String,
    #[serde(default)]
    pub timestamp: i64,
    #[serde(default)]
    pub title: String,
    #[serde(rename = "verifyCode", default)]
    pub verify_code: String,
}

fn is_media_playback_category(category: &str) -> bool {
    // Android Notification.CATEGORY_TRANSPORT identifies playback controls.
    // Match the category, so other notifications from video/music apps pass.
    category.trim().eq_ignore_ascii_case("transport")
}

impl NotificationMessage {
    pub fn is_media_playback(&self) -> bool {
        is_media_playback_category(&self.category)
    }
}

/// Callback code `onResult` values observed in `NotifTransClient` and
/// `NotificationTransServiceImpl`.
pub mod result_code {
}

/// `com.xiaomi.dist.notification.trans.encryption.AesCrypto` — AES-256-GCM
/// (`AES/GCM/NoPadding`, 12-byte random IV, 128-bit tag).
pub struct AesCrypto;

impl AesCrypto {
    pub const GCM_IV_LENGTH: usize = 12;
    pub const GCM_TAG_LENGTH: usize = 16;

    /// `AesCrypto.aesGcmEncrypt`: returns `12-byte IV || ciphertext || 16-byte tag`.
#[cfg(target_os = "linux")]
    pub fn aes_gcm_encrypt(plaintext: &[u8], key: &[u8; 32]) -> anyhow::Result<Vec<u8>> {
        use aes_gcm::{
            aead::{Aead, KeyInit},
            Aes256Gcm, Nonce,
        };
        use rand::Rng;

        let mut iv = [0u8; Self::GCM_IV_LENGTH];
        rand::rng().fill_bytes(&mut iv);
        let cipher = Aes256Gcm::new_from_slice(key)
            .map_err(|_| anyhow::anyhow!("invalid AES-256 key"))?;
        let ciphertext = cipher
            .encrypt(&Nonce::try_from(&iv[..]).expect("12-byte AES-GCM nonce"), plaintext)
            .map_err(|_| anyhow::anyhow!("AES-256-GCM encryption failed"))?;
        let mut out = Vec::with_capacity(Self::GCM_IV_LENGTH + ciphertext.len());
        out.extend_from_slice(&iv);
        out.extend_from_slice(&ciphertext);
        Ok(out)
    }

    /// `AesCrypto.aesGcmDecrypt`: expects `12-byte IV || ciphertext || 16-byte tag` (`>= 28` bytes).
    pub fn aes_gcm_decrypt(encrypted: &[u8], key: &[u8; 32]) -> anyhow::Result<Vec<u8>> {
        use aes_gcm::{
            aead::{Aead, KeyInit},
            Aes256Gcm, Nonce,
        };

        if encrypted.len() < Self::GCM_IV_LENGTH + Self::GCM_TAG_LENGTH {
            anyhow::bail!("encrypted notification payload shorter than 28 bytes");
        }
        let (iv, body) = encrypted.split_at(Self::GCM_IV_LENGTH);
        let cipher = Aes256Gcm::new_from_slice(key)
            .map_err(|_| anyhow::anyhow!("invalid AES-256 key"))?;
        cipher
            .decrypt(&Nonce::try_from(&iv[..]).expect("12-byte AES-GCM nonce"), body)
            .map_err(|_| anyhow::anyhow!("AES-256-GCM decryption failed"))
    }
}

/// HyperOS messages can mix plain metadata (for example the app title) with
/// encrypted fields. The outer authenticated D2D session already protects the
/// message. Only a field with an AES-GCM envelope is passed to field decryption;
/// a present but invalid GCM envelope still fails closed.
fn decode_received_field(value: &str, key: &[u8; 32]) -> anyhow::Result<String> {
    use base64::Engine;
    let compact: String = value.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if let Ok(encrypted) = base64::engine::general_purpose::STANDARD.decode(&compact) {
        if encrypted.len() >= AesCrypto::GCM_IV_LENGTH + AesCrypto::GCM_TAG_LENGTH {
            let plaintext = AesCrypto::aes_gcm_decrypt(&encrypted, key)?;
            return String::from_utf8(plaintext).map_err(Into::into);
        }
    }
    Ok(value.to_owned())
}

/// Decode a 32-byte `encryptionKey` from Base64 (`EncryptionKeyManager.java:201`)
/// with a 64-character hex fallback.
pub fn decode_encryption_key(encoded: &str) -> anyhow::Result<[u8; 32]> {
    use base64::Engine;
    let trimmed = encoded.trim();
    if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(trimmed) {
        if let Ok(arr) = <[u8; 32]>::try_from(bytes.as_slice()) {
            return Ok(arr);
        }
    }
    if let Ok(bytes) = hex::decode(trimmed) {
        if let Ok(arr) = <[u8; 32]>::try_from(bytes.as_slice()) {
            return Ok(arr);
        }
    }
    anyhow::bail!("encryptionKey is not a valid 32-byte Base64 or hex key")
}

/// Per-peer subscription state (`ISubscribeCallback` replies reflect it).
#[derive(Debug, Clone, Default)]
struct PeerState {
    client: Option<client::ClientHandshake>,
    /// Subscribed Android packages (`PARAM_APP_LIST`).
    apps: HashSet<String>,
    /// Pending key issued by `exc_key`, awaiting `ack_key` confirmation.
    pending_key: Option<([u8; 32], i32)>,
    /// Key established by `exc_key` and activated by `ack_key`.
    encryption_key: Option<[u8; 32]>,
    encryption_number: Option<i32>,
}
/// One persisted cross-device notification history item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationHistoryItem {
    pub id: i64,
    pub package_name: String,
    pub category: String,
    pub title: String,
    pub content: String,
    pub verify_code: String,
    pub device_name: String,
    pub peer_id: String,
    pub timestamp_ms: i64,
}

/// 已接收通知的展示钩子；回调执行前已经完成过滤、去重和历史写入。
pub trait NotificationSink: Send + Sync {
    /// 展示通知，不得再次走接收入口或重复写入历史。
    fn on_notification(&self, peer_id: &str, message: &NotificationMessage);

    fn on_status(&self, _status: &ClientStatus) {}
}

/// `notifi_trans` service.
pub struct NotifyTransService {
    peers: Mutex<HashMap<String, PeerState>>,
    sink: Mutex<Option<Arc<dyn NotificationSink>>>,
    history: Mutex<Vec<NotificationHistoryItem>>,
    history_path: Option<PathBuf>,
    recent: Mutex<delivery::ReplayCache>,
    reported_statuses: Mutex<HashMap<String, ClientStatus>>,
    /// 跨设备通知流转有效开关（由运行时总开关与通知流转分项开关共同决定）。
    relay_enabled: std::sync::atomic::AtomicBool,
}

impl Default for NotifyTransService {
    fn default() -> Self {
        Self::new()
    }
}

impl NotifyTransService {
    fn load_persisted_history(path: &std::path::Path) -> Vec<NotificationHistoryItem> {
        let Ok(bytes) = std::fs::read(path) else {
            return Vec::new();
        };
        let mut items = serde_json::from_slice::<Vec<NotificationHistoryItem>>(&bytes).unwrap_or_default();
        items.retain(|item| !is_media_playback_category(&item.category));
        items.truncate(100);
        items
    }

    fn save_persisted_history(&self, items: &[NotificationHistoryItem]) {
        let Some(path) = &self.history_path else { return };
        let result = (|| -> anyhow::Result<()> {
            use std::io::Write;
            #[cfg(unix)]
            use std::os::unix::fs::OpenOptionsExt;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
            let result = (|| -> anyhow::Result<()> {
                let mut opts = std::fs::OpenOptions::new();
                opts.write(true).create_new(true);
                #[cfg(unix)]
                opts.mode(0o600);
                let mut file = opts.open(&temporary)?;
                file.write_all(&serde_json::to_vec(items)?)?;
                file.sync_all()?;
                std::fs::rename(&temporary, path)?;
                Ok(())
            })();
            if result.is_err() { let _ = std::fs::remove_file(temporary); }
            result
        })();
        if let Err(error) = result {
            tracing::warn!(%error, "Unable to persist notification history");
        }
    }

    /// Sessions and tests keep history in memory. Only the daemon owns the
    /// persistent history, avoiding competing helper/daemon file writers.
    pub fn new() -> Self {
        Self {
            peers: Mutex::new(HashMap::new()),
            sink: Mutex::new(None),
            history: Mutex::new(Vec::new()),
            history_path: None,
            recent: Mutex::new(delivery::ReplayCache::default()),
            reported_statuses: Mutex::new(HashMap::new()),
            relay_enabled: std::sync::atomic::AtomicBool::new(true),
        }
    }

    /// 当前跨设备通知流转是否开启（同时受总开关与通知流转分项开关约束）。
    pub fn is_relay_enabled(&self) -> bool {
        self.relay_enabled
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn with_history_path(path: PathBuf) -> Self {
        Self {
            history: Mutex::new(Self::load_persisted_history(&path)),
            history_path: Some(path),
            ..Self::new()
        }
    }

    fn record_notification(&self, peer_id: &str, message: &NotificationMessage) -> NotificationHistoryItem {
        use std::sync::atomic::{AtomicI64, Ordering};
        static NEXT_ID: AtomicI64 = AtomicI64::new(1);
        let now_ms = chrono::Utc::now().timestamp_millis();
        let ts = if message.timestamp > 1_000_000_000_000 {
            message.timestamp
        } else if message.timestamp > 1_000_000_000 {
            message.timestamp * 1000
        } else {
            now_ms
        };
        let id = now_ms.saturating_mul(1000) + (NEXT_ID.fetch_add(1, Ordering::Relaxed) % 1000);
        let item = NotificationHistoryItem {
            id,
            package_name: message.package_name.trim().to_string(),
            category: message.category.trim().to_string(),
            title: message.title.trim().to_string(),
            content: message.content.trim().to_string(),
            verify_code: message.verify_code.trim().to_string(),
            device_name: if !message.device_name.trim().is_empty() {
                message.device_name.trim().to_string()
            } else {
                peer_id.trim().to_string()
            },
            peer_id: peer_id.trim().to_string(),
            timestamp_ms: ts,
        };
        let mut guard = self.history.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(0, item.clone());
        if guard.len() > 100 {
            guard.truncate(100);
        }
        self.save_persisted_history(&guard);
        item
    }

    pub fn list_history(&self) -> Vec<NotificationHistoryItem> {
        self.history.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn delete_history_item(&self, id: i64) -> bool {
        let mut guard = self.history.lock().unwrap_or_else(|e| e.into_inner());
        let before = guard.len();
        guard.retain(|item| item.id != id);
        let changed = guard.len() != before;
        if changed {
            self.save_persisted_history(&guard);
        }
        changed
    }

    pub fn clear_history(&self) {
        let mut guard = self.history.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
        self.save_persisted_history(&guard);
    }

    pub fn set_notification_sink(&self, sink: Arc<dyn NotificationSink>) {
        *self.sink.lock().unwrap() = Some(sink);
    }

    pub fn subscribed_apps(&self, peer_id: &str) -> Vec<String> {
        let peer_id = client::peer_key(peer_id);
        let peers = self.peers.lock().unwrap();
        let mut apps: Vec<String> = peers
            .get(&peer_id)
            .map(|state| state.apps.iter().cloned().collect())
            .unwrap_or_default();
        apps.sort();
        apps
    }

    pub fn has_encryption_key(&self, peer_id: &str) -> bool {
        self.peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&client::peer_key(peer_id))
            .map(|state| state.encryption_key.is_some())
            .unwrap_or(false)
    }

    pub fn encryption_key(&self, peer_id: &str) -> Option<[u8; 32]> {
        let guard = self.peers.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&client::peer_key(peer_id))
            .and_then(|state| state.encryption_key)
    }
    pub fn candidate_keys(&self, peer_id: &str, _enc_number: Option<i32>) -> Vec<[u8; 32]> {
        let mut keys = Vec::new();
        let guard = self.peers.lock().unwrap_or_else(|e| e.into_inner());
        let norm = client::peer_key(peer_id);
        if let Some(state) = guard.get(&norm) {
            if let Some(k) = state.encryption_key {
                keys.push(k);
            }
            if let Some((k, _)) = state.pending_key {
                keys.push(k);
            }
        }
        for (id, state) in guard.iter() {
            if id != &norm {
                if let Some(k) = state.encryption_key {
                    keys.push(k);
                }
            }
        }
        drop(guard);
        for persisted in mipush_cloud::load_persisted_peer_keys(&norm) {
            if !keys.contains(&persisted) {
                keys.push(persisted);
            }
        }
        keys
    }

    pub fn install_peer_encryption_key(&self, peer_id: &str, key: [u8; 32], number: i32) {
        let norm = client::peer_key(peer_id);
        let mut peers = self.peers.lock().unwrap_or_else(|e| e.into_inner());
        let state = peers.entry(norm.clone()).or_default();
        state.encryption_key = Some(key);
        state.encryption_number = Some(number);
        state.pending_key = None;
        drop(peers);
        mipush_cloud::persist_peer_encryption_key(&norm, key, number);
    }
    /// Transport entry point: a successful key callback yields both ack and
    /// subscribe, in that order. Failure callbacks never trigger a subscription.
    pub fn handle_named_topic_packets(&self, peer_id: &str, payload: &[u8]) -> Vec<Vec<u8>> {
        if !self.is_relay_enabled() {
            return Vec::new();
        }
        let Ok(entity) = MessageEntity::decode(payload) else { return Vec::new() };
        match entity.class_name.as_str() {
            constants::CLASS_KEY_CALLBACK | constants::CLASS_SUB_CALLBACK
            | constants::CLASS_QUERY_CALLBACK | constants::CLASS_UN_SUB_CALLBACK => {
                self.client_callback(peer_id, &entity)
            }
            _ => self.handle_entity(peer_id, &entity).into_iter().map(|reply| reply.encode()).collect(),
        }
    }

    /// Entity-level dispatch shared by the named-topic router and direct
    /// `publish` calls.
    pub fn handle_entity(&self, peer_id: &str, entity: &MessageEntity) -> Option<MessageEntity> {
        let normalized = client::peer_key(peer_id);
        let peer_id = normalized.as_str();
        match entity.class_name.as_str() {
            constants::CLASS_POST => {
                // `handleOnNotificationPost`: only `trans` is meaningful, and
                // the delivery is fire-and-forget.
                if entity.method_name == constants::METHOD_TRANS {
                    self.deliver(peer_id, entity);
                } else if entity.method_name == constants::METHOD_HANDLE {
                    self.deliver(peer_id, entity);
                }
                None
            }
            constants::CLASS_KEY_CALLBACK => {
                if entity.method_name == constants::METHOD_SUCCESS {
                    if let Some(result_val) = entity.get(constants::PARAM_RESULT) {
                        if let Ok(info) =
                            serde_json::from_value::<EncryptionInfo>(result_val.clone())
                        {
                            if let Ok(key) = decode_encryption_key(&info.encryption_key) {
                                {
                                    let mut peers =
                                        self.peers.lock().unwrap_or_else(|e| e.into_inner());
                                    let state = peers.entry(peer_id.to_string()).or_default();
                                    state.encryption_key = Some(key);
                                    state.encryption_number = Some(info.encryption_number);
                                    state.pending_key = None;
                                }
                                mipush_cloud::persist_peer_encryption_key(
                                    peer_id,
                                    key,
                                    info.encryption_number,
                                );
                                tracing::info!(
                                    enc_number = info.encryption_number,
                                    "notifi_trans client received key_callback and installed encryption key"
                                );
                                let mut ack = MessageEntity::new(
                                    constants::CLASS_TRANS,
                                    constants::METHOD_ACK_KEY,
                                );
                                ack.put(
                                    constants::PARAM_ENC_NUMBER,
                                    serde_json::json!(info.encryption_number),
                                );
                                return Some(ack);
                            }
                        }
                    }
                }
                None
            }
            constants::CLASS_TRANS => match entity.method_name.as_str() {
                constants::METHOD_SUB => {
                    let apps = entity.app_list();
                    let mut results = Vec::with_capacity(apps.len());
                    {
                        let mut peers = self.peers.lock().unwrap_or_else(|e| e.into_inner());
                        let state = peers.entry(peer_id.to_owned()).or_default();
                        for app in &apps {
                            state.apps.insert(app.package_name.clone());
                            results.push(SubscriptionResult {
                                app_info: app.clone(),
                                result_code: RESULT_SUCCESS,
                                reason: String::new(),
                            });
                        }
                    }
                    Some(callback(
                        constants::CLASS_SUB_CALLBACK,
                        serde_json::json!(results),
                    ))
                }
                constants::METHOD_UN_SUB => {
                    let apps = entity.app_list();
                    let mut results = Vec::with_capacity(apps.len());
                    {
                        let mut peers = self.peers.lock().unwrap_or_else(|e| e.into_inner());
                        let state = peers.entry(peer_id.to_owned()).or_default();
                        for app in &apps {
                            state.apps.remove(&app.package_name);
                            results.push(SubscriptionResult {
                                app_info: app.clone(),
                                result_code: RESULT_SUCCESS,
                                reason: String::new(),
                            });
                        }
                        if apps.is_empty() {
                            state.apps.clear();
                        }
                    }
                    Some(callback(
                        constants::CLASS_UN_SUB_CALLBACK,
                        serde_json::json!(results),
                    ))
                }
                constants::METHOD_QUERY => {
                    let code = if self.has_encryption_key(peer_id) {
                        RESULT_SUCCESS
                    } else {
                        CODE_NO_ENCRYPTION_KEY
                    };
                    let apps: Vec<serde_json::Value> = self
                        .subscribed_apps(peer_id)
                        .into_iter()
                        .map(|package_name| {
                            serde_json::json!({ "packageName": package_name })
                        })
                        .collect();
                    Some(callback_with_code(
                        constants::CLASS_QUERY_CALLBACK,
                        code,
                        serde_json::json!(apps),
                    ))
                }
                constants::METHOD_EXC_KEY => {
                    use base64::Engine;
                    let key = random_encryption_key();
                    let number = next_encryption_number();
                    {
                        let mut peers = self.peers.lock().unwrap_or_else(|e| e.into_inner());
                        let state = peers.entry(peer_id.to_owned()).or_default();
                        state.pending_key = Some((key, number));
                    }
                    let mut reply = MessageEntity::new(
                        constants::CLASS_KEY_CALLBACK,
                        constants::METHOD_SUCCESS,
                    );
                    reply.put(
                        constants::PARAM_RESULT,
                        serde_json::json!(EncryptionInfo {
                            encryption_key: base64::engine::general_purpose::STANDARD.encode(key),
                            encryption_number: number,
                        }),
                    );
                    Some(reply)
                }
                constants::METHOD_ACK_KEY => {
                    // `ackEncryptionKey`: activate the pending key if `enc_number` matches.
                    let number = entity.enc_number();
                    let mut peers = self.peers.lock().unwrap_or_else(|e| e.into_inner());
                    let matched = peers
                        .get_mut(peer_id)
                        .and_then(|state| {
                            let (key, pending_num) = state.pending_key?;
                            if Some(pending_num) == number {
                                state.encryption_key = Some(key);
                                state.encryption_number = Some(pending_num);
                                state.pending_key = None;
                                Some(())
                            } else {
                                None
                            }
                        })
                        .is_some();
                    if !matched {
                        tracing::warn!(%peer_id, "notifi_trans ack_key did not match the pending key");
                    }
                    None
                }
                constants::METHOD_HANDLE => {
                    self.deliver(peer_id, entity);
                    None
                }
                other => {
                    tracing::debug!(%peer_id, method = other, "unsupported notifi_trans method");
                    None
                }
            },
            other => {
                // Callback classes sent by the peer are consumed by its
                // client; a server-side receive is unexpected.
                tracing::debug!(%peer_id, class = other, "ignoring non-request notifi_trans class");
                None
            }
        }
    }

    fn deliver(&self, peer_id: &str, entity: &MessageEntity) {
        let Some(mut message) = entity.notification() else {
            tracing::warn!(%peer_id, "notifi_trans notification payload is missing or malformed");
            return;
        };
        if message.is_media_playback() {
            return;
        }
        let Some(key) = self.encryption_key(peer_id) else {
            tracing::warn!(%peer_id, "Notification received before key exchange completed");
            return;
        };
        for (name, field) in [("title", &mut message.title), ("content", &mut message.content), ("verify_code", &mut message.verify_code)] {
            if field.is_empty() { continue; }
            match decode_received_field(field, &key) {
                Ok(plain) => *field = plain,
                Err(_) => {
                    tracing::warn!(%peer_id, field = name, "Rejected notification with invalid authenticated ciphertext");
                    return;
                }
            }
        }
        self.publish_notification(peer_id, &message);
    }


    /// Builds the initial client handshake packets (`exc_key` + default `sub`)
    /// sent when a PC connects to a phone's `notifi_trans` topic.
    pub fn default_subscription_app_list() -> Vec<serde_json::Value> {
        let default_packages = [
            "com.android.incallui",
            "com.android.mms",
            "com.miui.mms",
            "com.tencent.mm",
            "com.tencent.mobileqq",
            "com.tencent.wework",
            "com.alibaba.android.rimet",
            "com.ss.android.lark",
            "com.coolapk.market",
            "com.xingin.xhs",
            "com.eg.android.AlipayGphone",
            "tv.danmaku.bili",
        ];
        default_packages
            .iter()
            .map(|pkg| serde_json::json!({ "packageName": *pkg, "firstInstallTime": 0 }))
            .collect()
    }

    pub fn build_client_query_packet() -> Vec<u8> {
        let query = MessageEntity::new(constants::CLASS_TRANS, constants::METHOD_QUERY);
        query.encode()
    }

    /// Builds `notificationTrans.exchangeEncryptionKey(local_device_id, callback)` JSON-RPC 2.0 request.
    pub fn build_jsonrpc_exchange_key(local_device_id: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "notificationTrans.exchangeEncryptionKey",
            "params": [
                local_device_id,
                {
                    "packageName": "com.milink.service",
                    "name": "EncryptionKeyCallback",
                    "handleName": "encryptionKeyCallback@1"
                }
            ]
        }))
        .unwrap_or_default()
    }

    /// Builds `notificationTrans.ackEncryptionKey(local_device_id, enc_number)` JSON-RPC 2.0 request.
    pub fn build_jsonrpc_ack_key(local_device_id: &str, enc_number: i32) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "notificationTrans.ackEncryptionKey",
            "params": [local_device_id, enc_number]
        }))
        .unwrap_or_default()
    }

    /// Builds `notificationTrans.subscribe(local_device_id, app_list, callback, "sub_remote")` JSON-RPC 2.0 request.
    pub fn build_jsonrpc_subscribe(local_device_id: &str) -> Vec<u8> {
        let app_list = Self::default_subscription_app_list();
        serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "notificationTrans.subscribe",
            "params": [
                local_device_id,
                app_list,
                {
                    "packageName": "com.milink.service",
                    "name": "SubscribeCallback",
                    "handleName": "subscribeCallback@1"
                },
                "sub_remote"
            ]
        }))
        .unwrap_or_default()
    }

}

fn callback(class_name: &str, result: serde_json::Value) -> MessageEntity {
    callback_with_code(class_name, RESULT_SUCCESS, result)
}

fn callback_with_code(class_name: &str, code: i32, result: serde_json::Value) -> MessageEntity {
    let mut reply = MessageEntity::new(class_name, constants::METHOD_RESULT);
    reply.put(constants::PARAM_CODE, serde_json::json!(code));
    reply.put(constants::PARAM_RESULT, result);
    reply
}

fn random_encryption_key() -> [u8; 32] {
    use rand::Rng;
    let mut key = [0u8; 32];
    rand::rng().fill_bytes(&mut key);
    key
}

fn next_encryption_number() -> i32 {
    // Xiaomi uses a `SecureRandom` number; a monotonic counter gives the same
    // "fresh key generation" semantics (the key itself is random).
    use std::sync::atomic::{AtomicI32, Ordering};
    static COUNTER: AtomicI32 = AtomicI32::new(1);
    COUNTER.fetch_add(1, Ordering::Relaxed)
}

impl InterconnectService for NotifyTransService {
    fn service_name(&self) -> &'static str {
        TOPIC
    }

    fn service_mask(&self) -> u32 {
        service_mask::NOTIFY_TRANS
    }





}

