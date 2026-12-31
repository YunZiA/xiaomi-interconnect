//! `com.xiaomi.trustservice:mitrustservice` 跨端解锁 QuickAuth Side-A 服务。
//!
//! 职责边界：
//! - 对 `event_name == 16 / 17`（Android MRM 设备证明查询）继续静默消费，绝不返回伪造或回环证明，
//!   避免手机远端 MRM 证书校验失败导致投屏会话被销毁；
//! - 对 QuickAuth Side-A 事件（`578` 状态查询、`595/594` TLS 密钥协商、`546/537` RSA-2048 绑定、
//!   `562/560` 解锁认证与签名）按官方 macOS `MiTrustService.framework` 协议完整应答。

use crate::host::lock_policy::LatchMutex;
use anyhow::Result;
use interconnect_core::sdk::{
    AuthenticatedTrust, ChannelContext, ChannelProfile, MediumPolicy, RpcChannelHandler,
    ServiceRegistry, ServiceSpec, TrustPolicy,
};
use rand::Rng;
use rsa::RsaPublicKey;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) mod crypto;
pub(crate) mod local_auth;
pub(crate) mod store;
#[cfg(test)]
mod tests;

use self::crypto::{
    aes_256_ecb_pkcs7_encrypt, build_auth_token_a_body, derive_shared_auth_id_a,
    encode_identity_pubkey_tlv, extract_challenge_from_auth_token_b, hmac_sha256, pubkey_hash_a,
    sign_auth_token_a,
};
use self::local_auth::{
    AuthCancelToken, LocalAuthError, LocalAuthVerifier, PlatformLocalAuthVerifier, UnlockGate,
};
use self::store::TrustKeyStore;

/// 官方手机与 Mac 使用的完整服务名。
pub(crate) const SERVICE: &str = "com.xiaomi.trustservice:mitrustservice";

const EVENT_MRM_STATUS_QUERY: i64 = 16;
const EVENT_MRM_STATUS_RESPONSE: i64 = 17;
const EVENT_QUICK_CANCEL_BINDING: i64 = 537;
const EVENT_QUICK_BIND_START_B: i64 = 546;
const EVENT_QUICK_BIND_REPLY_A: i64 = 547;
const EVENT_QUICK_CANCEL_USING: i64 = 560;
const EVENT_QUICK_AUTH_REQUEST_B: i64 = 562;
const EVENT_QUICK_AUTH_REPLY_A: i64 = 563;
const EVENT_SHARED_STATUS_REPLY_A: i64 = 65;
const EVENT_SHARED_STATUS_QUERY_B: i64 = 66;
const EVENT_QUICK_STATUS_REPLY_A: i64 = 577;
const EVENT_QUICK_STATUS_QUERY_B: i64 = 578;
const EVENT_TLS_SERVER_HELLO: i64 = 593;
const EVENT_TLS_CLIENT_KEY_EXCHANGE: i64 = 594;
const EVENT_TLS_CLIENT_HELLO: i64 = 595;

const ERR_AUTH_FAILED: i32 = 2;
const ERR_AUTH_CANCELLED: i32 = 3;
const ERR_INTERNAL: i32 = 1792;
const ERR_INVALID_STATE: i32 = 1793;
const ERR_NOT_LOGGED_IN: i32 = 1794;

const AUTH_STRENGTH_MAC: u8 = 2;
const LOCAL_AUTH_REASON: &str = "验证本机身份以解锁小米手机";
/// 首次绑定 TLS 会话密钥有效期（手机锁屏密码确认窗口最长 60 秒，预留 90 秒跨空闲重连窗口）。
const TLS_BIND_SESSION_TTL: Duration = Duration::from_secs(90);
/// 允许同时在后台等待本机身份认证的线程上限，防止异常入站消息耗尽线程资源。
const MAX_LOCAL_AUTH_THREADS: usize = 8;

/// 控制 `trust-local-auth` 并发线程数的 RAII 许可。
struct AuthThreadPermit {
    counter: Arc<AtomicUsize>,
}

impl AuthThreadPermit {
    fn try_acquire(counter: &Arc<AtomicUsize>) -> Option<Self> {
        let mut current = counter.load(Ordering::Acquire);
        loop {
            if current >= MAX_LOCAL_AUTH_THREADS {
                return None;
            }
            match counter.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(Self {
                        counter: Arc::clone(counter),
                    })
                }
                Err(observed) => current = observed,
            }
        }
    }
}

impl Drop for AuthThreadPermit {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Clone, Debug)]
struct TrustIdentity {
    account_uid: Option<String>,
    local_device_id: String,
    data_dir: PathBuf,
}

#[derive(Default)]
struct PeerTrustSession {
    tls_session_key: Option<([u8; 32], Instant)>,
    active_auth_cancel: Option<Arc<AuthCancelToken>>,
}

/// 本机身份验证生命周期事件（用于 macOS 投屏触发解锁时零延迟协调主窗口保序与投屏窗回焦）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalAuthLifecycle {
    Started,
    Finished,
}

/// 本机身份验证生命周期观察回调（非阻塞，由业务层按需监听）。
pub(crate) type LocalAuthObserver = Arc<dyn Fn(&str, LocalAuthLifecycle) + Send + Sync>;

/// 按对端引用计数管理 `LocalAuthLifecycle::Started / Finished` 的 RAII 守卫，
/// 避免重叠 `562` 请求中旧线程退场提前广播 `Finished` 导致守卫过早撤防。
struct LocalAuthLifecycleGuard {
    service: Arc<TrustService>,
    peer_key: String,
    peer_short: String,
}

impl Drop for LocalAuthLifecycleGuard {
    fn drop(&mut self) {
        let became_idle = self.service.active_local_auth_counts.with(|counts| {
            let Some(count) = counts.get_mut(&self.peer_key) else {
                return false;
            };
            if *count <= 1 {
                counts.remove(&self.peer_key);
                true
            } else {
                *count -= 1;
                false
            }
        });
        if became_idle {
            self.service
                .notify_local_auth(&self.peer_short, LocalAuthLifecycle::Finished);
        }
    }
}

/// 跨端解锁信任服务状态容器，由 `PluginHost` 持有并随身份/账号切换同步更新。
pub struct TrustService {
    identity: LatchMutex<TrustIdentity>,
    store: Arc<TrustKeyStore>,
    verifier: Arc<dyn LocalAuthVerifier>,
    unlock_gate: Arc<LatchMutex<Option<UnlockGate>>>,
    local_auth_observer: LatchMutex<Option<LocalAuthObserver>>,
    sessions: LatchMutex<HashMap<String, PeerTrustSession>>,
    active_local_auth_counts: LatchMutex<HashMap<String, usize>>,
    active_auth_threads: Arc<AtomicUsize>,
}

impl TrustService {
    /// 创建带默认平台验证器的信任服务实例。
    pub(crate) fn new(local_device_id: impl Into<String>, data_dir: PathBuf) -> Arc<Self> {
        let unlock_gate = Arc::new(LatchMutex::new(None));
        let verifier: Arc<dyn LocalAuthVerifier> =
            Arc::new(PlatformLocalAuthVerifier::new(unlock_gate.clone()));
        Self::with_verifier(local_device_id, data_dir, verifier, unlock_gate)
    }

    pub(crate) fn with_verifier(
        local_device_id: impl Into<String>,
        data_dir: PathBuf,
        verifier: Arc<dyn LocalAuthVerifier>,
        unlock_gate: Arc<LatchMutex<Option<UnlockGate>>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            identity: LatchMutex::new(TrustIdentity {
                account_uid: None,
                local_device_id: local_device_id.into(),
                data_dir,
            }),
            store: Arc::new(TrustKeyStore::default()),
            verifier,
            unlock_gate,
            local_auth_observer: LatchMutex::new(None),
            sessions: LatchMutex::new(HashMap::new()),
            active_local_auth_counts: LatchMutex::new(HashMap::new()),
            active_auth_threads: Arc::new(AtomicUsize::new(0)),
        })
    }

    /// 注册本机身份验证起止观察回调，在调用 `LAContext` 前与返回瞬间立即通知（不等待远端回包）。
    pub(crate) fn set_local_auth_observer(&self, observer: LocalAuthObserver) {
        self.local_auth_observer.with(|slot| *slot = Some(observer));
    }

    fn notify_local_auth(&self, peer_id: &str, event: LocalAuthLifecycle) {
        if let Some(observer) = self.local_auth_observer.with(|slot| slot.clone()) {
            observer(peer_id, event);
        }
    }

    /// 递增指定对端的本机认证活跃计数，仅在 `0 -> 1` 时广播 `Started` 并返回配对的 RAII 守卫。
    fn begin_local_auth_lifecycle(
        self: &Arc<Self>,
        peer_key: String,
        peer_short: String,
    ) -> LocalAuthLifecycleGuard {
        let became_active = self.active_local_auth_counts.with(|counts| {
            let entry = counts.entry(peer_key.clone()).or_insert(0);
            *entry += 1;
            *entry == 1
        });
        if became_active {
            self.notify_local_auth(&peer_short, LocalAuthLifecycle::Started);
        }
        LocalAuthLifecycleGuard {
            service: Arc::clone(self),
            peer_key,
            peer_short,
        }
    }

    /// 同步当前生效账号、设备标识及持久化目录。
    pub(crate) fn update_identity(
        &self,
        account_uid: Option<String>,
        local_device_id: &str,
        data_dir: PathBuf,
    ) {
        let account_changed = self.identity.with(|guard| {
            let changed = guard.account_uid != account_uid;
            guard.account_uid = account_uid;
            guard.local_device_id = local_device_id.to_owned();
            guard.data_dir = data_dir;
            changed
        });
        if account_changed {
            self.store.clear_cache();
        }
    }

    /// 切换账号或登出时清空账号态、取消进行中的本机验证并清理密钥缓存。
    pub(crate) fn clear_account_state(&self) {
        self.identity.with(|guard| {
            guard.account_uid = None;
        });
        self.cancel_all_auth();
        self.store.clear_cache();
    }

    /// 注入显式解锁门禁（全平台统一校验该对端当前存在由本机显式发起的解锁会话，默认 fail-closed）。
    pub(crate) fn set_unlock_gate(&self, gate: UnlockGate) {
        self.unlock_gate.with(|slot| {
            *slot = Some(gate);
        });
    }

    /// 检查指定对端当前是否存在由本机显式发起的跨端解锁会话（未配置门禁时默认拒绝）。
    fn is_unlock_session_allowed(&self, peer_key: &str) -> bool {
        let gate = self.unlock_gate.with(|slot| slot.clone());
        gate.is_some_and(|check| check(peer_key))
    }

    /// 取消指定对端正在进行的本机身份验证。
    pub(crate) fn cancel_peer_auth(&self, peer_id: &str) {
        let key = crate::continuity::netbus::peer::canonical_peer_key(peer_id);
        let token = self
            .sessions
            .with(|sessions| sessions.get_mut(&key).and_then(|sess| sess.active_auth_cancel.take()));
        if let Some(token) = token {
            token.cancel();
        }
    }

    /// 取消全部进行中的本机身份验证并清空临时 TLS 会话密钥。
    pub(crate) fn cancel_all_auth(&self) {
        let tokens: Vec<Arc<AuthCancelToken>> = self.sessions.with(|sessions| {
            let tokens = sessions
                .values_mut()
                .filter_map(|sess| sess.active_auth_cancel.take())
                .collect();
            sessions.clear();
            tokens
        });
        for token in tokens {
            token.cancel();
        }
    }

    fn identity_snapshot(&self) -> TrustIdentity {
        self.identity.with(|guard| guard.clone())
    }

    fn handle_status_check(&self, value: &Value, reply_event: i64) -> Vec<Vec<u8>> {
        let id = self.identity_snapshot();
        let Some(account_uid) = id.account_uid.as_deref().filter(|s| !s.trim().is_empty()) else {
            return vec![encode_error_event(reply_event, ERR_NOT_LOGGED_IN)];
        };
        if id.local_device_id.trim().is_empty() {
            return vec![encode_error_event(reply_event, ERR_NOT_LOGGED_IN)];
        }
        let Some(said_b) = value
            .get("shared_auth_id_B")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            return vec![encode_error_event(reply_event, ERR_INVALID_STATE)];
        };

        let said_a = derive_shared_auth_id_a(account_uid, &id.local_device_id);
        let stored_key = self
            .store
            .get(&id.data_dir, account_uid, &id.local_device_id, said_b);
        let caps = self.verifier.capabilities();
        let auth_support = caps.has_password || caps.has_biometry;

        let mut reply = serde_json::Map::new();
        reply.insert("event_name".into(), json!(reply_event));
        reply.insert("quick_auth_version_max".into(), json!(2));
        reply.insert("quick_auth_version_min".into(), json!(2));
        reply.insert("shared_auth_id_A".into(), json!(hex::encode(said_a)));

        if let Some(private_key) = stored_key {
            let public_key = RsaPublicKey::from(&private_key);
            match pubkey_hash_a(&public_key) {
                Ok(hash) => {
                    reply.insert("shared_auth_status_A".into(), json!(true));
                    reply.insert("pubkey_hash_A".into(), json!(hex::encode(hash)));
                }
                Err(_) => {
                    return vec![encode_error_event(reply_event, ERR_INTERNAL)];
                }
            }
        } else {
            reply.insert("shared_auth_status_A".into(), json!(false));
        }

        reply.insert("auth_support_A".into(), json!(auth_support));
        if caps.has_password {
            reply.insert("locksetting_password_type".into(), json!(true));
            reply.insert("locksetting_strength_A".into(), json!(AUTH_STRENGTH_MAC));
        }
        if caps.has_biometry {
            reply.insert("finger_status_A".into(), json!(true));
            reply.insert("finger_strength_A".into(), json!(AUTH_STRENGTH_MAC));
        }
        reply.insert("remote_password_is_support".into(), json!(false));
        reply.insert("remote_password_version_max".into(), json!(2));
        reply.insert("remote_password_version_min".into(), json!(2));

        tracing::info!(
            status = if reply.get("shared_auth_status_A") == Some(&json!(true)) {
                1i64
            } else {
                0i64
            },
            "MiTrustService 已回复 QuickAuth Side-A 状态查询"
        );
        vec![serde_json::to_vec(&Value::Object(reply)).unwrap_or_default()]
    }

    fn handle_tls_client_hello(&self, peer_key: &str, value: &Value) -> Vec<Vec<u8>> {
        if !self.is_unlock_session_allowed(peer_key) {
            tracing::warn!("拒绝未处于显式解锁会话中的 QuickAuth TLS ClientHello(595)");
            return Vec::new();
        }
        if value.get("client_hello").is_none() {
            return Vec::new();
        }
        let mut session_key = [0u8; 32];
        rand::rng().fill_bytes(&mut session_key);
        self.sessions.with(|sessions| {
            sessions
                .entry(peer_key.to_owned())
                .or_default()
                .tls_session_key = Some((session_key, Instant::now()));
        });
        let reply = json!({
            "event_name": EVENT_TLS_SERVER_HELLO,
            "sessionkey": hex::encode(session_key),
            "server_done": "server_done",
        });
        vec![serde_json::to_vec(&reply).unwrap_or_default()]
    }

    fn handle_tls_client_key_exchange(&self, peer_key: &str, value: &Value) -> Vec<Vec<u8>> {
        if !self.is_unlock_session_allowed(peer_key) {
            tracing::warn!("拒绝未处于显式解锁会话中的 QuickAuth TLS ClientKeyExchange(594)");
            return Vec::new();
        }
        let Some(hex_key) = value.get("sessionkey").and_then(Value::as_str) else {
            return Vec::new();
        };
        let Ok(bytes) = hex::decode(hex_key.trim()) else {
            return Vec::new();
        };
        let Ok(key_arr): Result<[u8; 32], _> = bytes.try_into() else {
            return Vec::new();
        };
        self.sessions.with(|sessions| {
            sessions
                .entry(peer_key.to_owned())
                .or_default()
                .tls_session_key = Some((key_arr, Instant::now()));
        });
        Vec::new()
    }

    fn handle_binding(&self, peer_key: &str, value: &Value) -> Vec<Vec<u8>> {
        if !self.is_unlock_session_allowed(peer_key) {
            tracing::warn!("拒绝未处于显式解锁会话中的 QuickAuth 绑定请求(546)");
            return vec![encode_error_event(EVENT_QUICK_BIND_REPLY_A, ERR_INVALID_STATE)];
        }
        let id = self.identity_snapshot();
        let Some(account_uid) = id.account_uid.as_deref().filter(|s| !s.trim().is_empty()) else {
            return vec![encode_error_event(EVENT_QUICK_BIND_REPLY_A, ERR_NOT_LOGGED_IN)];
        };
        if id.local_device_id.trim().is_empty() {
            return vec![encode_error_event(EVENT_QUICK_BIND_REPLY_A, ERR_NOT_LOGGED_IN)];
        }
        let Some(said_b) = value
            .get("shared_auth_id_B")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            return vec![encode_error_event(EVENT_QUICK_BIND_REPLY_A, ERR_INVALID_STATE)];
        };
        let session_key = self.sessions.with(|sessions| {
            sessions
                .get_mut(peer_key)
                .and_then(|sess| sess.tls_session_key.take())
                .and_then(|(key, created_at)| {
                    (created_at.elapsed() <= TLS_BIND_SESSION_TTL).then_some(key)
                })
        });
        let Some(session_key) = session_key else {
            return vec![encode_error_event(EVENT_QUICK_BIND_REPLY_A, ERR_INVALID_STATE)];
        };

        let private_key = match self
            .store
            .generate_and_store(&id.data_dir, account_uid, &id.local_device_id, said_b)
        {
            Ok(key) => key,
            Err(_) => {
                tracing::warn!("QuickAuth 绑定生成 RSA 密钥失败");
                return vec![encode_error_event(EVENT_QUICK_BIND_REPLY_A, ERR_INTERNAL)];
            }
        };
        let public_key = RsaPublicKey::from(&private_key);
        let Ok(identity_pubkey_tlv) = encode_identity_pubkey_tlv(&public_key) else {
            return vec![encode_error_event(EVENT_QUICK_BIND_REPLY_A, ERR_INTERNAL)];
        };
        let said_a = derive_shared_auth_id_a(account_uid, &id.local_device_id);
        let inner = json!({
            "shared_auth_id_A": hex::encode(said_a),
            "identityPubkeyA": hex::encode(identity_pubkey_tlv),
            "pubkey_signer": "apple",
        });
        let Ok(inner_bytes) = serde_json::to_vec(&inner) else {
            return vec![encode_error_event(EVENT_QUICK_BIND_REPLY_A, ERR_INTERNAL)];
        };
        let ciphertext = aes_256_ecb_pkcs7_encrypt(&session_key, &inner_bytes);
        let ciphertext_hex = hex::encode(&ciphertext);
        // 官方协议要求对十六进制密文 ASCII 字节做 HMAC-SHA256，而非原始密文字节。
        let hmac = hmac_sha256(&session_key, ciphertext_hex.as_bytes());
        let reply = json!({
            "event_name": EVENT_QUICK_BIND_REPLY_A,
            "ciphertext": ciphertext_hex,
            "hmac": hex::encode(hmac),
        });
        tracing::info!("MiTrustService 已生成并回复 QuickAuth 绑定公钥");
        vec![serde_json::to_vec(&reply).unwrap_or_default()]
    }

    fn handle_cancel_binding(&self, peer_key: &str) {
        self.sessions.with(|sessions| {
            if let Some(sess) = sessions.get_mut(peer_key) {
                sess.tls_session_key = None;
            }
        });
    }

    fn handle_using(self: &Arc<Self>, ctx: &ChannelContext, peer_key: &str, value: &Value) -> Vec<Vec<u8>> {
        if !self.is_unlock_session_allowed(peer_key) {
            tracing::warn!("拒绝未处于显式解锁会话中的 QuickAuth 解锁认证请求(562)");
            return vec![encode_error_event(EVENT_QUICK_AUTH_REPLY_A, ERR_INVALID_STATE)];
        }
        let id = self.identity_snapshot();
        let Some(account_uid) = id.account_uid.as_deref().filter(|s| !s.trim().is_empty()) else {
            return vec![encode_error_event(EVENT_QUICK_AUTH_REPLY_A, ERR_NOT_LOGGED_IN)];
        };
        if id.local_device_id.trim().is_empty() {
            return vec![encode_error_event(EVENT_QUICK_AUTH_REPLY_A, ERR_NOT_LOGGED_IN)];
        }
        let Some(said_b) = value
            .get("shared_auth_id_B")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            return vec![encode_error_event(EVENT_QUICK_AUTH_REPLY_A, ERR_INVALID_STATE)];
        };
        let Some(auth_token_b_hex) = value
            .get("auth_token_B")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        else {
            return vec![encode_error_event(EVENT_QUICK_AUTH_REPLY_A, ERR_INVALID_STATE)];
        };
        let Ok(auth_token_b) = hex::decode(auth_token_b_hex.trim()) else {
            return vec![encode_error_event(EVENT_QUICK_AUTH_REPLY_A, ERR_INTERNAL)];
        };
        let Ok(challenge_b) = extract_challenge_from_auth_token_b(&auth_token_b) else {
            tracing::warn!("QuickAuth 解析 auth_token_B 挑战失败");
            return vec![encode_error_event(EVENT_QUICK_AUTH_REPLY_A, ERR_INTERNAL)];
        };
        let Some(private_key) =
            self.store
                .get(&id.data_dir, account_uid, &id.local_device_id, said_b)
        else {
            tracing::warn!("QuickAuth 签名缺少已绑定的 RSA 私钥");
            return vec![encode_error_event(EVENT_QUICK_AUTH_REPLY_A, ERR_INTERNAL)];
        };

        let said_a = derive_shared_auth_id_a(account_uid, &id.local_device_id);
        let body = build_auth_token_a_body(&said_a, AUTH_STRENGTH_MAC, &challenge_b);

        let Some(permit) = AuthThreadPermit::try_acquire(&self.active_auth_threads) else {
            tracing::warn!("QuickAuth 本机验证并发线程已达上限，拒绝新的认证请求");
            return vec![encode_error_event(EVENT_QUICK_AUTH_REPLY_A, ERR_INTERNAL)];
        };

        // 先取消该对端旧验证，再登记本次取消令牌。
        let cancel = AuthCancelToken::new();
        let prev = self.sessions.with(|sessions| {
            sessions
                .entry(peer_key.to_owned())
                .or_default()
                .active_auth_cancel
                .replace(cancel.clone())
        });
        if let Some(prev) = prev {
            prev.cancel();
        }

        let service = Arc::clone(self);
        let sender = ctx.sender.clone();
        let peer_owned = peer_key.to_owned();
        let peer_short = ctx.peer.short_id.to_string();
        let cancel_for_thread = Arc::clone(&cancel);
        let spawn_res = std::thread::Builder::new()
            .name("trust-local-auth".into())
            .spawn(move || {
                let _permit = permit;
                let auth_result = {
                    let _lifecycle_guard =
                        service.begin_local_auth_lifecycle(peer_owned.clone(), peer_short.clone());
                    service.verifier.authenticate(
                        &peer_short,
                        LOCAL_AUTH_REASON,
                        &cancel_for_thread,
                    )
                };
                // 按指针匹配清理令牌，避免误删后续新发起的验证。
                service.sessions.with(|sessions| {
                    if let Some(sess) = sessions.get_mut(&peer_owned) {
                        if sess
                            .active_auth_cancel
                            .as_ref()
                            .is_some_and(|cur| Arc::ptr_eq(cur, &cancel_for_thread))
                        {
                            sess.active_auth_cancel = None;
                        }
                    }
                });
                if !sender.is_open() {
                    return;
                }
                match auth_result {
                    Ok(()) => {
                        if cancel_for_thread.is_cancelled() {
                            return;
                        }
                        match sign_auth_token_a(&private_key, &body) {
                            Ok(signed) => {
                                let reply = json!({
                                    "event_name": EVENT_QUICK_AUTH_REPLY_A,
                                    "auth_token_A": hex::encode(signed),
                                });
                                if let Ok(bytes) = serde_json::to_vec(&reply) {
                                    let _ = sender.send(bytes);
                                }
                                tracing::info!("MiTrustService 已签发 QuickAuth auth_token_A");
                            }
                            Err(_) => {
                                tracing::warn!("MiTrustService 签发 auth_token_A 失败");
                                let _ = sender.send(encode_error_event(
                                    EVENT_QUICK_AUTH_REPLY_A,
                                    ERR_INTERNAL,
                                ));
                            }
                        }
                    }
                    Err(LocalAuthError::Cancelled) => {
                        // 仅当由本地用户取消（而非远端 560 取消）时向手机回传取消错误码。
                        if !cancel_for_thread.is_cancelled() {
                            let _ = sender.send(encode_error_event(
                                EVENT_QUICK_AUTH_REPLY_A,
                                ERR_AUTH_CANCELLED,
                            ));
                        }
                    }
                    Err(LocalAuthError::Failed) => {
                        let _ = sender.send(encode_error_event(
                            EVENT_QUICK_AUTH_REPLY_A,
                            ERR_AUTH_FAILED,
                        ));
                    }
                }
            });
        if spawn_res.is_err() {
            cancel.cancel();
            return vec![encode_error_event(EVENT_QUICK_AUTH_REPLY_A, ERR_INTERNAL)];
        }

        // 同步立即回传 flash_timestamp，重置手机端 10 秒等待计时器。
        let flash = json!({
            "event_name": EVENT_QUICK_AUTH_REPLY_A,
            "flash_timestamp": true,
        });
        vec![serde_json::to_vec(&flash).unwrap_or_default()]
    }
}

fn encode_error_event(event_name: i64, error_code: i32) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "event_name": event_name,
        "error_code": error_code,
    }))
    .unwrap_or_default()
}

struct TrustServiceChannel {
    service: Arc<TrustService>,
}

impl RpcChannelHandler for TrustServiceChannel {
    fn on_message(&self, ctx: &ChannelContext, payload: &[u8]) -> Result<Vec<Vec<u8>>> {
        let Some(value) = serde_json::from_slice::<Value>(payload).ok() else {
            tracing::debug!(
                peer = %ctx.peer.short_id,
                channel_id = ctx.channel_id,
                "忽略无法解析的 MiTrustService 载荷"
            );
            return Ok(Vec::new());
        };
        let event = value
            .get("override_event_name")
            .or_else(|| value.get("event_name"))
            .and_then(Value::as_i64);

        // 保持 MRM 设备证明静默忽略的安全契约，绝不伪造或回环。
        if matches!(
            event,
            Some(EVENT_MRM_STATUS_QUERY) | Some(EVENT_MRM_STATUS_RESPONSE)
        ) {
            tracing::info!(
                peer = %ctx.peer.short_id,
                channel_id = ctx.channel_id,
                "MiTrustService 状态查询不返回伪造或回环证明"
            );
            return Ok(Vec::new());
        }

        // 纵深防御：QuickAuth 全部事件仅允许同小米账号已认证通道访问。
        if ctx.trust != AuthenticatedTrust::SameAccount {
            tracing::warn!(
                peer = %ctx.peer.short_id,
                channel_id = ctx.channel_id,
                trust = ?ctx.trust,
                event_name = ?event,
                "拒绝非同账号通道上的 MiTrustService QuickAuth 事件"
            );
            return Ok(Vec::new());
        }

        let peer_key = crate::continuity::netbus::peer::canonical_peer_key(&ctx.peer.short_id.to_string());
        if let Some(error_code) = value.get("error_code").and_then(Value::as_i64) {
            if error_code != 0 {
                tracing::warn!(
                    status = error_code,
                    "MiTrustService 收到对端错误码"
                );
                self.service.handle_cancel_binding(&peer_key);
                self.service.cancel_peer_auth(&peer_key);
                return Ok(Vec::new());
            }
        }

        let replies = match event {
            // 文件服务发起的共享认证查询使用 66 → 65，仍按现有同账号校验和真实绑定状态应答。
            Some(EVENT_SHARED_STATUS_QUERY_B) => {
                self.service.handle_status_check(&value, EVENT_SHARED_STATUS_REPLY_A)
            }
            Some(EVENT_QUICK_STATUS_QUERY_B) => {
                self.service.handle_status_check(&value, EVENT_QUICK_STATUS_REPLY_A)
            }
            Some(EVENT_TLS_CLIENT_HELLO) => self.service.handle_tls_client_hello(&peer_key, &value),
            Some(EVENT_TLS_CLIENT_KEY_EXCHANGE) => {
                self.service.handle_tls_client_key_exchange(&peer_key, &value)
            }
            Some(EVENT_QUICK_BIND_START_B) => self.service.handle_binding(&peer_key, &value),
            Some(EVENT_QUICK_CANCEL_BINDING) => {
                self.service.handle_cancel_binding(&peer_key);
                Vec::new()
            }
            Some(EVENT_QUICK_AUTH_REQUEST_B) => {
                self.service.handle_using(ctx, &peer_key, &value)
            }
            Some(EVENT_QUICK_CANCEL_USING) => {
                self.service.cancel_peer_auth(&peer_key);
                Vec::new()
            }
            _ => {
                tracing::debug!(
                    peer = %ctx.peer.short_id,
                    channel_id = ctx.channel_id,
                    event_name = ?event,
                    "忽略未处理的 MiTrustService 入站事件"
                );
                Vec::new()
            }
        };
        Ok(replies)
    }

    fn on_close(&self, ctx: &ChannelContext, reason: interconnect_core::sdk::CloseReason) {
        let peer_key = crate::continuity::netbus::peer::canonical_peer_key(&ctx.peer.short_id.to_string());
        // 手机 MiTrustService/CommService 空闲约 35 秒会主动回收通道，但 LockScreenUIActivity
        // 等待用户输入锁屏密码最长可达 60 秒；此处仅取消进行中的本机认证，保留绑定 TLS 密钥
        // 由显式 537、绑定消费、账号/停机重置或 90 秒 TTL 清理。
        self.service.cancel_peer_auth(&peer_key);
        tracing::debug!(
            peer = %ctx.peer.short_id,
            channel_id = ctx.channel_id,
            ?reason,
            "MiTrustService 兼容通道已关闭"
        );
    }
}

/// 登记 `com.xiaomi.trustservice:mitrustservice` RPC 处理器与 WLAN 线路配置。
pub(crate) fn register(registry: &ServiceRegistry, service: Arc<TrustService>) -> Result<()> {
    registry.register_rpc(
        ServiceSpec {
            canonical_name: SERVICE.into(),
            aliases: vec!["mitrustservice".into()],
            capability_mask: 0,
            profile: ChannelProfile {
                trust_policy: TrustPolicy::SameAccount,
                medium_policy: MediumPolicy::Any,
                idle_timeout: Duration::from_secs(60),
            },
            mdns_extensions: Vec::new(),
        },
        Arc::new(TrustServiceChannel { service }),
    )?;
    registry.set_wlan_profile(
        SERVICE,
        crate::services::auxiliary_wlan_profile(0x30, true),
    )
}
