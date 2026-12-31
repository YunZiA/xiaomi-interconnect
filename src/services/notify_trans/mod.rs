//! `notifi_trans` MessageCenter 主题：跨设备通知流转服务。
//!
//! 对齐 `com.xiaomi.dist.notification.trans`：
//! * 通过 `MessageOptionsV3{dstDeviceList=[device], sendType}` 与
//!   `MessageDataV2{extendData=UTF-8 JSON}` 发布动态命名主题 `notifi_trans`。
//! * 载荷为 Gson `MessageEntity{className, methodName, data}` JSON。
//! * 服务端（`NotifTransSvcMessage.handleOnServerSubscribe`）处理
//!   `exc_key`、`handle`、`ack_key`、`un_sub`、`sub`、`query`；`post`
//!   （`noti_post`）投递 `NotificationMessage`。
//! * 响应格式：
//!   - `sub_callback` / `un_sub_callback` / `query_callback`：
//!     `methodName="result"`，`data={code, result:[…]}`。
//!   - `key_callback` 成功：`methodName="success"`，
//!     `data={result:{encryptionKey, encryptionNumber}}`；失败：
//!     `methodName="error"`，`data={code, error}`。
//!   - `handle`、`ack_key` 与 `trans` 为单向消息，无回包。
//!
//! 密钥协商（`exc_key` → `key_callback`）下发用于保护转发通知正文的对称密钥
//! （`AesCrypto`：AES-256-GCM，格式为 Base64 编码的 12 字节 IV + 密文 + 16 字节 tag）。
//! 密钥在收到匹配的 `encryptionNumber` 的 `ack_key` 确认前保持挂起状态。

mod client;
mod delivery;
mod history;
pub use history::NotificationSource;
pub use client::{ClientPhase, ClientRouteGuard, ClientStatus};
pub mod mipush_cloud;
pub(crate) mod rpc_handler;
pub(crate) mod topic_handler;
pub(crate) mod session_activity;

use crate::host::lock_policy::{CacheMutex, CriticalMutex, LatchMutex};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::services::{service_mask, InterconnectService};

/// MessageCenter 主题名（对应 `NotifTransConstants.TOPIC`）。
pub const TOPIC: &str = "notifi_trans";

/// 通知流转结果状态码（对应 `NotificationTransServiceImpl` 与 `SubscriptionManager`）。
pub const RESULT_FAIL: i32 = 0;
pub const RESULT_SUCCESS: i32 = 1;
pub const CODE_SWITCH_OFF: i32 = -1;
pub const CODE_NO_PERMISSION: i32 = -2;
pub const CODE_NO_ENCRYPTION_KEY: i32 = -3;

/// `NotifTransConstants` 方法名、类名与参数名常量。
pub mod constants {
    pub const METHOD_SUB: &str = "sub";
    pub const METHOD_UN_SUB: &str = "un_sub";
    pub const METHOD_QUERY: &str = "query";
    pub const METHOD_HANDLE: &str = "handle";
    pub const METHOD_TRANS: &str = "trans";
    pub const METHOD_EXC_KEY: &str = "exc_key";
    pub const METHOD_ACK_KEY: &str = "ack_key";
    pub const METHOD_RESULT: &str = "result";
    /// `key_callback` 成功时使用 `methodName="success"`。
    pub const METHOD_SUCCESS: &str = "success";
    /// `key_callback` 失败时使用 `methodName="error"`。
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

/// 对应 Gson `MessageEntity`（JSON 键名对齐 `@Expose` 字段名）。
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

    /// 读取 `app_list` 列表：包含 `SubscriptionAppInfo` 对象（`{packageName, firstInstallTime}`），
    /// 同时兼容旧发送端直接传入包名字符串的格式。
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

    /// 将 `data.message` 解析为 [`NotificationMessage`]。
    pub fn notification(&self) -> Option<NotificationMessage> {
        self.get(constants::PARAM_MESSAGE)
            .and_then(|value| serde_json::from_value(value.clone()).ok())
    }
}

/// 订阅应用元数据（对应 `DeviceSubInfo.SubscriptionAppInfo`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionAppInfo {
    #[serde(rename = "packageName", default)]
    pub package_name: String,
    #[serde(rename = "firstInstallTime", default)]
    pub first_install_time: i64,
}

/// `sub_callback.result` 中的单应用订阅结果（对应 `SubscriptionResult`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionResult {
    #[serde(rename = "appInfo")]
    pub app_info: SubscriptionAppInfo,
    #[serde(rename = "resultCode")]
    pub result_code: i32,
    #[serde(rename = "reason", default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

/// `key_callback` 成功响应中的加密密钥信息（对应 `EncryptionInfo`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncryptionInfo {
    #[serde(rename = "encryptionKey")]
    pub encryption_key: String,
    #[serde(rename = "encryptionNumber")]
    pub encryption_number: i32,
}

/// `trans` / `handle` 投递的跨设备通知载荷（对应 `NotificationMessage`）。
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
    #[serde(default, deserialize_with = "deserialize_i64_lenient")]
    pub timestamp: i64,
    #[serde(default)]
    pub title: String,
    #[serde(rename = "verifyCode", default)]
    pub verify_code: String,
}

/// 兼容整数、数字字符串或空值的宽松 `i64` 反序列化，避免端侧字段类型差异导致整条通知丢弃。
fn deserialize_i64_lenient<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct LenientI64Visitor;

    impl serde::de::Visitor<'_> for LenientI64Visitor {
        type Value = i64;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("i64 整数或十进制数字字符串")
        }

        fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
            Ok(v)
        }

        fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            i64::try_from(v).map_err(|_| E::custom("时间戳整数超出 i64 范围"))
        }

        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            let trimmed = v.trim();
            if trimmed.is_empty() {
                return Ok(0);
            }
            trimmed
                .parse::<i64>()
                .map_err(|_| E::custom(format!("无效的整数时间戳字符串: {trimmed}")))
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(0)
        }
    }

    deserializer.deserialize_any(LenientI64Visitor)
}

/// 将外部协议或持久化中的 Unix 时间戳归一化为毫秒（2017-07-14 至 2100-01-01）。
/// 自动识别秒/毫秒/微秒/纳秒；`0`、负数或 `uptimeMillis` 等非真实 Unix 纪元值返回 `None`。
pub(crate) fn normalize_wire_timestamp_ms(raw: i64) -> Option<i64> {
    const MIN_EPOCH_SEC: i64 = 1_500_000_000;
    const MAX_EPOCH_SEC: i64 = 4_102_444_800;

    if (MIN_EPOCH_SEC..=MAX_EPOCH_SEC).contains(&raw) {
        Some(raw * 1_000)
    } else if (MIN_EPOCH_SEC * 1_000..=MAX_EPOCH_SEC * 1_000).contains(&raw) {
        Some(raw)
    } else if (MIN_EPOCH_SEC * 1_000_000..=MAX_EPOCH_SEC * 1_000_000).contains(&raw) {
        Some(raw / 1_000)
    } else if (MIN_EPOCH_SEC as i128 * 1_000_000_000..=i64::MAX as i128).contains(&(raw as i128)) {
        Some(raw / 1_000_000)
    } else {
        None
    }
}

fn is_media_playback_category(category: &str) -> bool {
    // Android `Notification.CATEGORY_TRANSPORT` 标识媒体播控通知，按 category 精确过滤以放行音视频应用的其他普通通知。
    category.trim().eq_ignore_ascii_case("transport")
}

impl NotificationMessage {
    pub fn is_media_playback(&self) -> bool {
        is_media_playback_category(&self.category)
    }
}

/// 预留回调状态码模块（对应 `NotifTransClient` 与 `NotificationTransServiceImpl` 的 `onResult` 回调码）。
pub mod result_code {
}

/// 通知正文对称加解密（对应 `com.xiaomi.dist.notification.trans.encryption.AesCrypto`，
/// 采用 `AES/GCM/NoPadding`、12 字节随机 IV 与 128 位认证标签）。
pub struct AesCrypto;

impl AesCrypto {
    pub const GCM_IV_LENGTH: usize = 12;
    pub const GCM_TAG_LENGTH: usize = 16;

    /// 加密通知明文：返回 `12 字节 IV || 密文 || 16 字节 tag`（对应 `AesCrypto.aesGcmEncrypt`）。
    #[cfg(any(target_os = "linux", test))]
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

    /// 解密通知载荷：期望格式为 `12 字节 IV || 密文 || 16 字节 tag`（不少于 28 字节，对应 `AesCrypto.aesGcmDecrypt`）。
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

/// HyperOS 通知可能混合明文元数据（如应用标题）与加密字段，外层已认证 D2D 会话本身
/// 已提供传输保护。仅对具备合法 AES-GCM 信封长度的 Base64 字段执行解密；格式看似
/// 密文但校验失败时仍按 fail-closed 拒绝。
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

/// 从 Base64（对应 `EncryptionKeyManager`）或 64 位十六进制回退格式解码 32 字节 `encryptionKey`。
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

/// 按对端设备维护的通知订阅与密钥状态。
#[derive(Debug, Clone, Default)]
struct PeerState {
    client: Option<client::ClientHandshake>,
    /// 已订阅的 Android 应用包名集合（对应 `PARAM_APP_LIST`）。
    apps: HashSet<String>,
    /// `exc_key` 已下发、等待 `ack_key` 确认的挂起密钥。
    pending_key: Option<([u8; 32], i32)>,
    /// 经 `exc_key` 协商并由 `ack_key` 激活的当前密钥。
    encryption_key: Option<[u8; 32]>,
    encryption_number: Option<i32>,
}
/// 单条持久化的跨设备通知历史记录。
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

/// `notifi_trans` 跨设备通知流转服务。
pub struct NotifyTransService {
    pub(crate) cloud: Arc<mipush_cloud::MiPushCloud>,
    peers: CriticalMutex<HashMap<String, PeerState>>,
    sink: LatchMutex<Option<Arc<dyn NotificationSink>>>,
    history: CriticalMutex<history::History>,
    history_path: Option<PathBuf>,
    recent: CacheMutex<delivery::ReplayCache>,
    reported_statuses: CacheMutex<HashMap<String, ClientStatus>>,
    /// 跨设备通知流转有效开关（由运行时总开关与通知流转分项开关共同决定）。
    relay_enabled: std::sync::atomic::AtomicBool,
    /// 账号切换后，旧会话的路由句柄不再影响同 ID 的新会话。
    route_generation: std::sync::atomic::AtomicU64,
    /// 开关切换时唤醒业务线程以立即推送 `exc_key` / `un_sub`。
    business_wake: LatchMutex<Option<Arc<dyn Fn() + Send + Sync>>>,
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
        for item in &mut items {
            // 修复历史文件中遗留的秒/微秒/纳秒或异常 `Notification.when` 时间戳；
            // 若 `id` 由本机接收毫秒 * 1000 生成，可据此恢复真实接收时刻。
            if let Some(normalized) = normalize_wire_timestamp_ms(item.timestamp_ms) {
                item.timestamp_ms = normalized;
            } else if let Some(recovered) = normalize_wire_timestamp_ms(item.id / 1000) {
                item.timestamp_ms = recovered;
            }
        }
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

    /// 临时会话与测试仅在内存中保存历史；仅守护进程绑定持久化文件路径，避免多进程竞争写入。
    pub fn new() -> Self {
        Self {
            cloud: Default::default(),
            peers: CriticalMutex::new(HashMap::new(), "通知流转会话状态"),
            sink: LatchMutex::new(None),
            history: CriticalMutex::new(history::History::default(), "通知历史记录"),
            history_path: None,
            recent: CacheMutex::new_default("通知重放去重缓存"),
            reported_statuses: CacheMutex::new_default("通知流转诊断快照"),
            relay_enabled: std::sync::atomic::AtomicBool::new(true),
            route_generation: std::sync::atomic::AtomicU64::new(0),
            business_wake: LatchMutex::new(None),
        }
    }

    pub(crate) fn set_business_wake(&self, wake: Arc<dyn Fn() + Send + Sync>) {
        self.business_wake.with(|slot| *slot = Some(wake));
    }

    pub(super) fn wake_business(&self) {
        if let Some(wake) = self.business_wake.with(|slot| slot.clone()) {
            wake();
        }
    }

    /// 当前跨设备通知流转是否开启（同时受总开关与通知流转分项开关约束）。
    pub fn is_relay_enabled(&self) -> bool {
        self.relay_enabled
            .load(std::sync::atomic::Ordering::Acquire)
            && !self.peers.is_poisoned()
    }

    pub fn with_history_path(path: PathBuf) -> Self {
        Self {
            history: CriticalMutex::new(
                history::History::load(Self::load_persisted_history(&path)),
                "通知历史记录",
            ),
            history_path: Some(path),
            ..Self::new()
        }
    }

    fn record_notification(&self, peer_id: &str, message: &NotificationMessage) -> NotificationHistoryItem {
        use std::sync::atomic::{AtomicI64, Ordering};
        static NEXT_ID: AtomicI64 = AtomicI64::new(1);
        // 统一使用本机接收时刻，避免手机端时钟偏移、陈旧 `Notification.when` 或 `uptimeMillis` 导致展示时间错乱。
        let now_ms = chrono::Utc::now().timestamp_millis();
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
            timestamp_ms: now_ms,
        };
        if let Ok(mut guard) = self.history.lock() {
            guard.push(item.clone());
            self.save_persisted_history(guard.items());
        }
        item
    }

    pub fn list_history(&self) -> Vec<NotificationHistoryItem> {
        self.history_page(0, usize::MAX)
    }

    pub(crate) fn history_page(&self, offset: usize, limit: usize) -> Vec<NotificationHistoryItem> {
        let Ok(history) = self.history.lock() else {
            return Vec::new();
        };
        history.items().iter().skip(offset).take(limit).cloned().collect()
    }

    /// 在同一历史版本内提取来源索引和当前页。回调只能读取内存，图标查询和文件操作须在锁外进行。
    pub(crate) fn read_history<T>(
        &self,
        select: impl FnOnce(&[NotificationHistoryItem], Arc<Vec<NotificationSource>>) -> T,
    ) -> T {
        match self.history.lock() {
            Ok(history) => select(history.items(), history.sources()),
            Err(_) => select(&[], Arc::new(Vec::new())),
        }
    }

    /// 整组删除只持锁、落盘一次。返回实际删除数，调用方可识别过期的选择。
    pub(crate) fn delete_history_items(&self, ids: &HashSet<i64>) -> usize {
        let Ok(mut guard) = self.history.lock() else {
            return 0;
        };
        let deleted = guard.delete(ids);
        if deleted > 0 {
            self.save_persisted_history(guard.items());
        }
        deleted
    }

    pub fn clear_history(&self) {
        self.history.teardown(|guard| {
            *guard = history::History::default();
            self.save_persisted_history(guard.items());
        });
    }

    /// 账号切换时释放所有通知会话密钥与状态，不能供新账号复用。
    pub(crate) fn clear_account_peers(&self) {
        self.route_generation.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.peers.teardown(|peers| {
            for state in peers.values_mut() {
                if let Some(client) = state.client.as_mut() { client.clear_subscription_receipt(); }
            }
            peers.clear();
        });
        self.clear_reported_statuses();
    }

    pub fn set_notification_sink(&self, sink: Arc<dyn NotificationSink>) {
        self.sink.with(|slot| *slot = Some(sink));
    }

    pub fn subscribed_apps(&self, peer_id: &str) -> Vec<String> {
        let peer_id = client::peer_key(peer_id);
        let Ok(peers) = self.peers.lock() else {
            return Vec::new();
        };
        let mut apps: Vec<String> = peers
            .get(&peer_id)
            .map(|state| state.apps.iter().cloned().collect())
            .unwrap_or_default();
        apps.sort();
        apps
    }

    pub fn has_encryption_key(&self, peer_id: &str) -> bool {
        self.encryption_key(peer_id).is_some()
    }

    pub fn encryption_key(&self, peer_id: &str) -> Option<[u8; 32]> {
        let guard = self.peers.lock().ok()?;
        guard
            .get(&client::peer_key(peer_id))
            .and_then(|state| state.encryption_key)
    }
    pub fn candidate_keys(&self, peer_id: &str, _enc_number: Option<i32>) -> Vec<[u8; 32]> {
        let mut keys = Vec::new();
        let Ok(guard) = self.peers.lock() else {
            return Vec::new();
        };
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
        for persisted in mipush_cloud::load_persisted_peer_keys(&self.cloud, &norm) {
            if !keys.contains(&persisted) {
                keys.push(persisted);
            }
        }
        keys
    }

    pub fn install_peer_encryption_key(&self, peer_id: &str, key: [u8; 32], number: i32) {
        let norm = client::peer_key(peer_id);
        let Ok(mut peers) = self.peers.lock() else {
            return;
        };
        let state = peers.entry(norm.clone()).or_default();
        state.encryption_key = Some(key);
        state.encryption_number = Some(number);
        state.pending_key = None;
        drop(peers);
        mipush_cloud::persist_peer_encryption_key(&self.cloud, &norm, key, number);
    }
    /// 命名主题传输入口：成功收到 `key_callback` 时按顺序返回 `ack_key` 与 `sub` 报文；
    /// 失败回调绝不触发订阅。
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

    /// 命名主题路由与直连 `publish` 共用的实体分派入口。
    pub fn handle_entity(&self, peer_id: &str, entity: &MessageEntity) -> Option<MessageEntity> {
        if self.peers.is_poisoned() {
            return None;
        }
        let normalized = client::peer_key(peer_id);
        let peer_id = normalized.as_str();
        match entity.class_name.as_str() {
            constants::CLASS_POST => {
                // `handleOnNotificationPost`：仅 `trans` / `handle` 有效，投递均为单向无应答。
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
                                    let mut peers = self.peers.lock().ok()?;
                                    let state = peers.entry(peer_id.to_string()).or_default();
                                    state.encryption_key = Some(key);
                                    state.encryption_number = Some(info.encryption_number);
                                    state.pending_key = None;
                                }
                                mipush_cloud::persist_peer_encryption_key(
                                    &self.cloud,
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
                        let mut peers = self.peers.lock().ok()?;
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
                        let mut peers = self.peers.lock().ok()?;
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
                        let mut peers = self.peers.lock().ok()?;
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
                    // `ackEncryptionKey`：仅当 `enc_number` 与挂起密钥编号匹配时才激活密钥。
                    let number = entity.enc_number();
                    let mut peers = self.peers.lock().ok()?;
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
                // 对端发来的回调类消息本应由发起方客户端消费，服务端收到属异常情形。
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


    /// 构造 PC 连接手机 `notifi_trans` 主题时默认订阅的应用列表。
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
            "com.sankuai.meituan",
            "com.taobao.taobao",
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

    /// 构造 `notificationTrans.exchangeEncryptionKey(local_device_id, callback)` JSON-RPC 2.0 请求。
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

    /// 构造 `notificationTrans.ackEncryptionKey(local_device_id, enc_number)` JSON-RPC 2.0 请求。
    pub fn build_jsonrpc_ack_key(local_device_id: &str, enc_number: i32) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "notificationTrans.ackEncryptionKey",
            "params": [local_device_id, enc_number]
        }))
        .unwrap_or_default()
    }

    /// 构造 `notificationTrans.subscribe(local_device_id, app_list, callback, "sub_remote")` JSON-RPC 2.0 请求。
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
    // 上游使用 `SecureRandom` 生成密钥编号；此处用单调计数器提供同等“每次握手生成新编号”语义（密钥本身仍随机生成）。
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

