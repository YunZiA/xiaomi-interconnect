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

use std::collections::{HashMap, HashSet};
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
    pub const PARAM_ERROR: &str = "error";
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
            .map(|value| value as i32)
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
    #[serde(rename = "encryptionKey", default)]
    pub encryption_key: String,
    #[serde(rename = "encryptionNumber", default)]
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

/// Callback code `onResult` values observed in `NotifTransClient` and
/// `NotificationTransServiceImpl`.
pub mod result_code {
    pub const FAIL: i32 = super::RESULT_FAIL;
    /// `INotificationTransCallback.onResult(1, …)` — request accepted.
    pub const SUCCESS: i32 = super::RESULT_SUCCESS;
    pub const SWITCH_OFF: i32 = super::CODE_SWITCH_OFF;
    pub const NO_PERMISSION: i32 = super::CODE_NO_PERMISSION;
    pub const NO_ENCRYPTION_KEY: i32 = super::CODE_NO_ENCRYPTION_KEY;
    /// `onResult(-10, …)` — publish failed.
    pub const PUBLISH_FAILED: i32 = -10;
}

/// `com.xiaomi.dist.notification.trans.encryption.AesCrypto` — AES-256-GCM
/// (`AES/GCM/NoPadding`, 12-byte random IV, 128-bit tag).
pub struct AesCrypto;

impl AesCrypto {
    pub const AES_KEY_LENGTH: usize = 32;
    pub const GCM_IV_LENGTH: usize = 12;
    pub const GCM_TAG_LENGTH: usize = 16;

    pub fn generate_aes_gcm_key() -> [u8; 32] {
        random_encryption_key()
    }

    /// `AesCrypto.aesGcmEncrypt`: returns `12-byte IV || ciphertext || 16-byte tag`.
    pub fn aes_gcm_encrypt(plaintext: &[u8], key: &[u8; 32]) -> anyhow::Result<Vec<u8>> {
        use aes_gcm::{
            aead::{Aead, KeyInit},
            Aes256Gcm, Nonce,
        };
        use rand::RngCore;

        let mut iv = [0u8; Self::GCM_IV_LENGTH];
        rand::thread_rng().fill_bytes(&mut iv);
        let cipher = Aes256Gcm::new_from_slice(key)
            .map_err(|_| anyhow::anyhow!("invalid AES-256 key"))?;
        let ciphertext = cipher
            .encrypt(Nonce::from_slice(&iv), plaintext)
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
            .decrypt(Nonce::from_slice(iv), body)
            .map_err(|_| anyhow::anyhow!("AES-256-GCM decryption failed"))
    }
}

/// Encrypt a notification text field into Base64 (`Base64.NO_WRAP` of `IV || ciphertext || tag`).
pub fn encrypt_notification_field(plaintext: &str, key: &[u8; 32]) -> anyhow::Result<String> {
    use base64::Engine;
    let encrypted = AesCrypto::aes_gcm_encrypt(plaintext.as_bytes(), key)?;
    Ok(base64::engine::general_purpose::STANDARD.encode(encrypted))
}

/// Decrypt a Base64-encoded notification text field (`EncryptionKeyManager.aesGcmDecrypt`).
pub fn decrypt_notification_field(ciphertext_b64: &str, key: &[u8; 32]) -> anyhow::Result<String> {
    use base64::Engine;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(ciphertext_b64.trim())
        .map_err(|e| anyhow::anyhow!("invalid Base64 notification field: {e}"))?;
    let bytes = AesCrypto::aes_gcm_decrypt(&raw, key)?;
    String::from_utf8(bytes).map_err(|e| anyhow::anyhow!("decrypted notification field not UTF-8: {e}"))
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

/// Host hook for forwarded notifications (`NotificationController` side).
pub trait NotificationSink: Send + Sync {
    /// Deliver one forwarded `NotificationMessage`.
    fn on_notification(&self, peer_id: &str, message: &NotificationMessage);
}

/// `notifi_trans` service.
pub struct NotifyTransService {
    peers: Mutex<HashMap<String, PeerState>>,
    sink: Mutex<Option<Arc<dyn NotificationSink>>>,
    history: Mutex<Vec<NotificationHistoryItem>>,
    /// Outbound publish hook: `(device_id, encoded MessageEntity)`.
    publisher: Mutex<Option<Arc<dyn Fn(&str, Vec<u8>) + Send + Sync>>>,
}

impl Default for NotifyTransService {
    fn default() -> Self {
        Self::new()
    }
}

impl NotifyTransService {
    fn persisted_history_path() -> std::path::PathBuf {
        crate::daemon::default_data_directory().join("notification_history.json")
    }

    fn load_persisted_history() -> Vec<NotificationHistoryItem> {
        let Ok(bytes) = std::fs::read(Self::persisted_history_path()) else {
            return Vec::new();
        };
        serde_json::from_slice::<Vec<NotificationHistoryItem>>(&bytes).unwrap_or_default()
    }

    fn save_persisted_history(items: &[NotificationHistoryItem]) {
        if let Ok(bytes) = serde_json::to_vec(items) {
            let _ = std::fs::write(Self::persisted_history_path(), bytes);
        }
    }

    pub fn new() -> Self {
        Self {
            peers: Mutex::new(HashMap::new()),
            sink: Mutex::new(None),
            history: Mutex::new(Self::load_persisted_history()),
            publisher: Mutex::new(None),
        }
    }

    pub fn record_notification(&self, peer_id: &str, message: &NotificationMessage) -> NotificationHistoryItem {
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
        Self::save_persisted_history(&guard);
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
            Self::save_persisted_history(&guard);
        }
        changed
    }

    pub fn clear_history(&self) {
        let mut guard = self.history.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
        Self::save_persisted_history(&guard);
    }

    pub fn set_notification_sink(&self, sink: Arc<dyn NotificationSink>) {
        *self.sink.lock().unwrap() = Some(sink);
    }

    /// Wire the MessageCenter publish path (topic [`TOPIC`], peer-directed).
    pub fn set_publisher(&self, publisher: Arc<dyn Fn(&str, Vec<u8>) + Send + Sync>) {
        *self.publisher.lock().unwrap() = Some(publisher);
    }

    pub fn subscribed_apps(&self, peer_id: &str) -> Vec<String> {
        let peers = self.peers.lock().unwrap();
        let mut apps: Vec<String> = peers
            .get(peer_id)
            .map(|state| state.apps.iter().cloned().collect())
            .unwrap_or_default();
        apps.sort();
        apps
    }

    pub fn has_encryption_key(&self, peer_id: &str) -> bool {
        self.peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(peer_id)
            .map(|state| state.encryption_key.is_some())
            .unwrap_or(false)
    }

    pub fn has_pending_encryption_key(&self, peer_id: &str) -> bool {
        self.peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(peer_id)
            .map(|state| state.pending_key.is_some())
            .unwrap_or(false)
    }
    pub fn encryption_key(&self, peer_id: &str) -> Option<[u8; 32]> {
        let guard = self.peers.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(peer_id)
            .and_then(|state| state.encryption_key)
            .or_else(|| guard.values().find_map(|state| state.encryption_key))
    }

    pub fn install_peer_encryption_key(&self, peer_id: &str, key: [u8; 32], number: i32) {
        let mut peers = self.peers.lock().unwrap_or_else(|e| e.into_inner());
        let state = peers.entry(peer_id.to_string()).or_default();
        state.encryption_key = Some(key);
        state.encryption_number = Some(number);
        state.pending_key = None;
    }
    /// Handle one inbound named-topic payload and return the response bytes
    /// to publish back (or `None` for fire-and-forget methods).
    pub fn handle_named_topic(
        &self,
        peer_id: &str,
        topic_name: &str,
        base_data: &[u8],
        extend_data: &[u8],
    ) -> Option<Vec<u8>> {
        if topic_name != TOPIC {
            return None;
        }
        let entity = match MessageEntity::decode(extend_data) {
            Ok(entity) => entity,
            Err(error) => {
                tracing::warn!(%peer_id, %error, "notifi_trans payload is not valid JSON");
                return None;
            }
        };
        // `shouldUseLinkMode`: BLE-capable peers send an empty baseData; the
        // payload then travels as a SUPPORT_LINK fragment set.
        if !base_data.is_empty() && base_data[0] != 0 {
            tracing::debug!(%peer_id, "notifi_trans non-link payload ignored");
        }
        let response = self.handle_entity(peer_id, &entity);
        response.map(|entity| entity.encode())
    }

    /// Entity-level dispatch shared by the named-topic router and direct
    /// `publish` calls.
    pub fn handle_entity(&self, peer_id: &str, entity: &MessageEntity) -> Option<MessageEntity> {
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
                                tracing::info!(
                                    %peer_id,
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
        if let Some(key) = self.encryption_key(peer_id) {
            if let Ok(plain) = decrypt_notification_field(&message.title, &key) {
                message.title = plain;
            }
            if let Ok(plain) = decrypt_notification_field(&message.content, &key) {
                message.content = plain;
            }
            if let Ok(plain) = decrypt_notification_field(&message.verify_code, &key) {
                message.verify_code = plain;
            }
        }
        let _ = self.record_notification(peer_id, &message);
        if let Some(sink) = self.sink.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            sink.on_notification(peer_id, &message);
        }
    }

    /// Publish one entity to `peer_id` through the wired MessageCenter path.
    pub fn publish(&self, peer_id: &str, entity: &MessageEntity) -> anyhow::Result<()> {
        let publisher = self
            .publisher
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| anyhow::anyhow!("notifi_trans publisher is not wired"))?;
        publisher(peer_id, entity.encode());
        Ok(())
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

    /// Builds an `un_sub` packet for all default packages so the phone clears
    /// any stale `DeviceSubInfo` (e.g. with an outdated `deviceType`) before
    /// re-creating it on the following `sub` call.
    pub fn build_client_unsubscribe_packet() -> Vec<u8> {
        let mut un_sub = MessageEntity::new(constants::CLASS_TRANS, constants::METHOD_UN_SUB);
        un_sub.put(
            constants::PARAM_APP_LIST,
            serde_json::json!(Self::default_subscription_app_list()),
        );
        un_sub.encode()
    }

    pub fn build_client_query_packet() -> Vec<u8> {
        let query = MessageEntity::new(constants::CLASS_TRANS, constants::METHOD_QUERY);
        query.encode()
    }

    fn migrated_peers() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
        static MIGRATED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
            std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));
        &MIGRATED
    }

    pub fn needs_device_type_migration(peer_id: &str) -> bool {
        !Self::migrated_peers()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&peer_id.trim().to_ascii_uppercase())
    }

    pub fn mark_device_type_migrated(peer_id: &str) {
        Self::migrated_peers()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(peer_id.trim().to_ascii_uppercase());
    }

    pub fn build_client_init_packets() -> Vec<Vec<u8>> {
        let exc_key = MessageEntity::new(constants::CLASS_TRANS, constants::METHOD_EXC_KEY);
        let mut sub = MessageEntity::new(constants::CLASS_TRANS, constants::METHOD_SUB);
        sub.put(
            constants::PARAM_APP_LIST,
            serde_json::json!(Self::default_subscription_app_list()),
        );
        vec![exc_key.encode(), sub.encode()]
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
        let default_packages = [
            "com.android.mms",
            "com.miui.mms",
            "com.tencent.mm",
            "com.tencent.mobileqq",
            "com.alibaba.android.rimet",
            "com.ss.android.lark",
            "com.xingin.xhs",
            "com.Coolapk.market",
            "com.eg.android.AlipayGphone",
            "com.sankuai.meituan",
            "com.jingdong.app.mall",
            "com.taobao.taobao",
            "tv.danmaku.bili",
        ];
        let app_list: Vec<serde_json::Value> = default_packages
            .iter()
            .map(|pkg| serde_json::json!({ "packageName": *pkg, "firstInstallTime": 0 }))
            .collect();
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

    /// Drop all state for a peer (connection teardown).
    pub fn forget_peer(&self, peer_id: &str) {
        self.peers.lock().unwrap().remove(peer_id);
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
    use rand::RngCore;
    let mut key = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut key);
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

    async fn on_start(&self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn on_connection_ready(
        &self,
        _peer_id: &str,
        _transport: &dyn crate::transport::TransportConnection,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn on_payload_received(&self, peer_id: &str, payload: &[u8]) -> anyhow::Result<()> {
        if let Some(response) = self.handle_named_topic(peer_id, TOPIC, &[], payload) {
            if let Some(publisher) = self.publisher.lock().unwrap().clone() {
                publisher(peer_id, response);
            }
        }
        Ok(())
    }

    async fn on_connection_closed(&self, peer_id: &str) {
        self.forget_peer(peer_id);
    }

    async fn on_stop(&self) -> anyhow::Result<()> {
        self.peers.lock().unwrap().clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(method: &str, data: serde_json::Value) -> MessageEntity {
        let mut entity = MessageEntity::new(constants::CLASS_TRANS, method);
        if let serde_json::Value::Object(map) = data {
            for (key, value) in map {
                entity.put(key, value);
            }
        }
        entity
    }

    #[test]
    fn subscribe_uses_object_app_list_and_returns_results() {
        let service = NotifyTransService::new();
        let entity = request(
            constants::METHOD_SUB,
            serde_json::json!({
                "app_list": [
                    {"packageName": "com.miui.notes", "firstInstallTime": 123},
                    "com.legacy.app"
                ]
            }),
        );
        let response = service
            .handle_named_topic("peer-1", TOPIC, &[], &entity.encode())
            .unwrap();
        let reply = MessageEntity::decode(&response).unwrap();
        assert_eq!(reply.class_name, constants::CLASS_SUB_CALLBACK);
        assert_eq!(reply.method_name, constants::METHOD_RESULT);
        assert_eq!(
            reply.get(constants::PARAM_CODE).unwrap(),
            &serde_json::json!(RESULT_SUCCESS)
        );
        let results: Vec<SubscriptionResult> =
            serde_json::from_value(reply.get(constants::PARAM_RESULT).unwrap().clone()).unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].result_code, RESULT_SUCCESS);
        assert_eq!(results[0].app_info.first_install_time, 123);
        assert_eq!(service.subscribed_apps("peer-1"), ["com.legacy.app", "com.miui.notes"]);
    }

    #[test]
    fn query_returns_package_name_objects() {
        let service = NotifyTransService::new();
        let sub = request(
            constants::METHOD_SUB,
            serde_json::json!({"app_list": [{"packageName": "com.miui.notes"}]}),
        );
        service.handle_named_topic("peer-1", TOPIC, &[], &sub.encode());
        let response = service
            .handle_named_topic(
                "peer-1",
                TOPIC,
                &[],
                &request(constants::METHOD_QUERY, serde_json::json!({})).encode(),
            )
            .unwrap();
        let reply = MessageEntity::decode(&response).unwrap();
        assert_eq!(reply.class_name, constants::CLASS_QUERY_CALLBACK);
        assert_eq!(
            reply.get(constants::PARAM_CODE).unwrap(),
            &serde_json::json!(CODE_NO_ENCRYPTION_KEY)
        );
        assert_eq!(
            reply.get(constants::PARAM_RESULT).unwrap(),
            &serde_json::json!([{"packageName": "com.miui.notes"}])
        );
    }

    #[test]
    fn key_exchange_returns_base64_key_and_ack_activates_key() {
        let service = NotifyTransService::new();
        let response = service
            .handle_named_topic(
                "peer-1",
                TOPIC,
                &[],
                &request(constants::METHOD_EXC_KEY, serde_json::json!({})).encode(),
            )
            .unwrap();
        let reply = MessageEntity::decode(&response).unwrap();
        assert_eq!(reply.class_name, constants::CLASS_KEY_CALLBACK);
        assert_eq!(reply.method_name, constants::METHOD_SUCCESS);
        let info: EncryptionInfo =
            serde_json::from_value(reply.get(constants::PARAM_RESULT).unwrap().clone()).unwrap();
        let decoded_key = decode_encryption_key(&info.encryption_key).unwrap();
        assert_eq!(decoded_key.len(), 32);
        assert!(service.has_pending_encryption_key("peer-1"));
        assert!(!service.has_encryption_key("peer-1"));

        let ack = request(
            constants::METHOD_ACK_KEY,
            serde_json::json!({"enc_number": info.encryption_number}),
        );
        assert!(service
            .handle_named_topic("peer-1", TOPIC, &[], &ack.encode())
            .is_none());
        assert!(service.has_encryption_key("peer-1"));
        assert!(!service.has_pending_encryption_key("peer-1"));

        // Once activated, query reports RESULT_SUCCESS (1).
        let query_resp = service
            .handle_named_topic(
                "peer-1",
                TOPIC,
                &[],
                &request(constants::METHOD_QUERY, serde_json::json!({})).encode(),
            )
            .unwrap();
        let query_reply = MessageEntity::decode(&query_resp).unwrap();
        assert_eq!(
            query_reply.get(constants::PARAM_CODE).unwrap(),
            &serde_json::json!(RESULT_SUCCESS)
        );

        // Verify AES-256-GCM field encryption/decryption roundtrip.
        let ct = encrypt_notification_field("secret code 1234", &decoded_key).unwrap();
        let pt = decrypt_notification_field(&ct, &decoded_key).unwrap();
        assert_eq!(pt, "secret code 1234");
    }

    #[test]
    fn handle_delivers_typed_notification_without_reply() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Recorder(Mutex<Option<NotificationMessage>>, AtomicUsize);
        impl NotificationSink for Recorder {
            fn on_notification(&self, _peer_id: &str, message: &NotificationMessage) {
                *self.0.lock().unwrap() = Some(message.clone());
                self.1.fetch_add(1, Ordering::SeqCst);
            }
        }

        let service = NotifyTransService::new();
        let recorder = Arc::new(Recorder(Mutex::new(None), AtomicUsize::new(0)));
        service.set_notification_sink(recorder.clone());
        let entity = request(
            constants::METHOD_HANDLE,
            serde_json::json!({
                "message": {
                    "category": "im",
                    "content": "hello",
                    "packageName": "com.miui.notes",
                    "title": "Note",
                    "notificationId": 7,
                    "timestamp": 1700000000
                }
            }),
        );
        assert!(service
            .handle_named_topic("peer-1", TOPIC, &[], &entity.encode())
            .is_none());
        assert_eq!(recorder.1.load(Ordering::SeqCst), 1);
        let message = recorder.0.lock().unwrap().clone().unwrap();
        assert_eq!(message.content, "hello");
        assert_eq!(message.notification_id, 7);
    }

    #[test]
    fn unknown_topic_class_and_method_are_ignored() {
        let service = NotifyTransService::new();
        assert!(service
            .handle_named_topic("peer-1", "other_topic", &[], b"{}")
            .is_none());
        assert!(service
            .handle_named_topic("peer-1", TOPIC, &[], b"not-json")
            .is_none());
        let unknown = request("nope", serde_json::json!({}));
        assert!(service
            .handle_named_topic("peer-1", TOPIC, &[], &unknown.encode())
            .is_none());
        let callback_class = MessageEntity::new(constants::CLASS_SUB_CALLBACK, "result");
        assert!(service
            .handle_named_topic("peer-1", TOPIC, &[], &callback_class.encode())
            .is_none());
    }

    #[test]
    fn client_key_callback_installs_key_and_emits_ack_key() {
        use base64::Engine;

        let service = NotifyTransService::new();
        let init_packets = NotifyTransService::build_client_init_packets();
        assert_eq!(init_packets.len(), 2);

        let key = [0x42u8; 32];
        let mut key_cb = MessageEntity::new(constants::CLASS_KEY_CALLBACK, constants::METHOD_SUCCESS);
        key_cb.put(
            constants::PARAM_RESULT,
            serde_json::json!(EncryptionInfo {
                encryption_key: base64::engine::general_purpose::STANDARD.encode(key),
                encryption_number: 77,
            }),
        );
        let ack_bytes = service
            .handle_named_topic("phone-peer", TOPIC, &[], &key_cb.encode())
            .expect("client must emit ack_key on key_callback");
        let ack_entity = MessageEntity::decode(&ack_bytes).unwrap();
        assert_eq!(ack_entity.class_name, constants::CLASS_TRANS);
        assert_eq!(ack_entity.method_name, constants::METHOD_ACK_KEY);
        assert_eq!(ack_entity.enc_number(), Some(77));
        assert_eq!(service.encryption_key("phone-peer"), Some(key));
    }
}
