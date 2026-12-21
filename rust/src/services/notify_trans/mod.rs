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
/// Host hook for forwarded notifications (`NotificationController` side).
pub trait NotificationSink: Send + Sync {
    /// Deliver one forwarded `NotificationMessage`.
    fn on_notification(&self, peer_id: &str, message: &NotificationMessage);
}

/// `notifi_trans` service.
pub struct NotifyTransService {
    peers: Mutex<HashMap<String, PeerState>>,
    sink: Mutex<Option<Arc<dyn NotificationSink>>>,
    /// Outbound publish hook: `(device_id, encoded MessageEntity)`.
    publisher: Mutex<Option<Arc<dyn Fn(&str, Vec<u8>) + Send + Sync>>>,
}

impl Default for NotifyTransService {
    fn default() -> Self {
        Self::new()
    }
}

impl NotifyTransService {
    pub fn new() -> Self {
        Self {
            peers: Mutex::new(HashMap::new()),
            sink: Mutex::new(None),
            publisher: Mutex::new(None),
        }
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
        self.peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(peer_id)
            .and_then(|state| state.encryption_key)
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
}
