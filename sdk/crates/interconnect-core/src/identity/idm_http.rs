//! 小米 IDM 在线证书申请使用的加密表单传输。
//!
//! 对应 Mi Connect 证书与 Lyra 设备管理端点使用的线路格式。
//! 本模块刻意与高层客户端分离，使所有请求共享同一套 nonce/会话密钥/AES-GCM 规则；
//! 账号密钥与派生会话密钥绝不通过 `Debug` 或 tracing 暴露。

use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes256Gcm, Nonce,
};
use anyhow::{anyhow, bail, Context};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use rand::{Rng, RngExt};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;

const ONLINE_HOST: &str = "https://idm.api.io.mi.com";
const ALPHANUMERIC: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

/// 对应 `miconnect` SID 的小米 Passport 凭据。
///
/// 不得派生 `Debug`：除 `user_id` 外均为认证敏感数据。
#[derive(Clone)]
pub struct PassportAuth {
    pub c_user_id: String,
    pub ssecurity: String,
    pub service_token: String,
    pub user_id: String,
}

impl PassportAuth {
    pub fn from_token(token: &super::account::ServiceToken) -> Self {
        Self {
            c_user_id: token.c_user_id.clone(),
            ssecurity: token.ssecurity.clone(),
            service_token: token.service_token.clone(),
            user_id: token.user_id.clone(),
        }
    }

    fn validate(&self) -> anyhow::Result<()> {
        if self.c_user_id.is_empty()
            || self.ssecurity.is_empty()
            || self.service_token.is_empty()
            || self.user_id.is_empty()
        {
            bail!("incomplete Xiaomi miconnect credential")
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestProfile {
    /// 证书服务：SHA-1 签名与小米协议请求头。
    Certificate,
    /// Lyra 设备管理：SHA-256 签名与 `SHA-ALGORITHM` 请求头。
    #[cfg(target_os = "linux")]
    DeviceManager,
}

impl RequestProfile {
    fn signature(&self, input: &[u8]) -> Vec<u8> {
        match self {
            Self::Certificate => Sha1::digest(input).to_vec(),
            #[cfg(target_os = "linux")]
            Self::DeviceManager => Sha256::digest(input).to_vec(),
        }
    }
}

/// 注入单次请求的随机材料。仅公开以支持确定性协议测试；生产调用方应使用 `random()`。
#[derive(Clone)]
pub struct RequestEntropy {
    pub nonce: [u8; 12],
    pub iv: [u8; 12],
    pub rc4_hash: String,
}

impl RequestEntropy {
    pub fn random() -> Self {
        let mut nonce = [0u8; 12];
        rand::rng().fill_bytes(&mut nonce[..8]);
        let minute = (crate::util::clock::unix_seconds() / 60) as u32;
        nonce[8..].copy_from_slice(&minute.to_be_bytes());

        let mut iv = [0u8; 12];
        rand::rng().fill_bytes(&mut iv);

        let mut rng = rand::rng();
        let rc4_hash: String = (0..10)
            .map(|_| ALPHANUMERIC[rng.random_range(0..ALPHANUMERIC.len())] as char)
            .collect();

        Self {
            nonce,
            iv,
            rc4_hash,
        }
    }

    fn validate(&self) -> anyhow::Result<()> {
        if self.rc4_hash.len() != 10
            || !self
                .rc4_hash
                .bytes()
                .all(|byte| ALPHANUMERIC.contains(&byte))
        {
            bail!("rc4_hash__ must contain exactly 10 ASCII alphanumeric bytes")
        }
        Ok(())
    }
}

/// 已完整构造的请求。因请求头和表单均含账号凭据，刻意不实现 `Debug`。
struct PreparedRequest {
    headers: BTreeMap<&'static str, String>,
    form: BTreeMap<&'static str, String>,
    session_key: [u8; 32],
}

#[derive(Debug)]
struct XiaomiHttpStatusError {
    status: u16,
    api_code: Option<i64>,
    message_hint: Option<&'static str>,
}

impl XiaomiHttpStatusError {
    fn is_refreshable_auth_failure(&self) -> bool {
        self.status == 401 && matches!(self.api_code, Some(2 | 3 | 11))
    }
}

impl fmt::Display for XiaomiHttpStatusError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.api_code, self.message_hint) {
            (Some(code), Some(hint)) => write!(
                formatter,
                "Xiaomi IDM HTTP status {} (API code {code}, category {hint})",
                self.status
            ),
            (Some(code), None) => write!(
                formatter,
                "Xiaomi IDM HTTP status {} (API code {code})",
                self.status
            ),
            (None, Some(hint)) => write!(
                formatter,
                "Xiaomi IDM HTTP status {} (category {hint})",
                self.status
            ),
            (None, None) => write!(formatter, "Xiaomi IDM HTTP status {}", self.status),
        }
    }
}

impl std::error::Error for XiaomiHttpStatusError {}

/// 小米客户端在以下服务端鉴权失败时会刷新 `miconnect` 服务令牌：
/// 令牌无效（code 2）、令牌过期（code 3）与请求签名无效（code 11）；
/// code 11 也可能源于 `serviceToken` 与 `ssecurity` 来自不同的登录交换。
pub fn is_refreshable_auth_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<XiaomiHttpStatusError>()
            .is_some_and(XiaomiHttpStatusError::is_refreshable_auth_failure)
    })
}

#[derive(Clone)]
pub struct XiaomiHttpClient {
    client: reqwest::Client,
    host: String,
}

impl XiaomiHttpClient {
    pub fn online() -> anyhow::Result<Self> {
        Ok(Self {
            client: crate::util::tls::client_builder()
                .https_only(true)
                .connect_timeout(std::time::Duration::from_secs(10))
                .timeout(std::time::Duration::from_secs(10))
                // Continuity APK 使用 OkHttp 4.9.3 并在证书路由中声明 PROTOCAL-HTTP2；
                // 保持可见客户端标识与 ALPN 能力与其对齐。
                .user_agent("okhttp/4.9.3")
                .build()
                .context("build Xiaomi HTTP client")?,
            host: ONLINE_HOST.to_string(),
        })
    }

    pub async fn post_json(
        &self,
        auth: &PassportAuth,
        path: &str,
        payload: &serde_json::Value,
        profile: RequestProfile,
    ) -> anyhow::Result<serde_json::Value> {
        self.post_json_with_entropy(auth, path, payload, profile, RequestEntropy::random())
            .await
    }

    async fn post_json_with_entropy(
        &self,
        auth: &PassportAuth,
        path: &str,
        payload: &serde_json::Value,
        profile: RequestProfile,
        entropy: RequestEntropy,
    ) -> anyhow::Result<serde_json::Value> {
        validate_path(path)?;
        let plaintext = serde_json::to_vec(payload).context("serialize Xiaomi request JSON")?;
        let prepared = prepare_request(auth, path, &plaintext, profile, &entropy)?;
        let url = format!("{}{}", self.host.trim_end_matches('/'), path);

        let mut request = self.client.post(url).form(&prepared.form);
        for (name, value) in &prepared.headers {
            request = request.header(*name, value);
        }

        let response = request
            .send()
            .await
            .context("send Xiaomi encrypted request")?;
        let status = response.status();
        let encrypted = response
            .bytes()
            .await
            .context("read Xiaomi encrypted response")?;
        if !status.is_success() {
            // 小米服务端对鉴权失败返回小型明文 JSON；参照 APK 仅读取其中的数字 `code`
            // 与脱敏后的类别提示，不向外暴露原始响应体、账号数据或请求秘密。
            let error_json = serde_json::from_slice::<serde_json::Value>(&encrypted).ok();
            let api_code = error_json
                .as_ref()
                .and_then(|json| json.get("code").and_then(serde_json::Value::as_i64));
            let message_hint = error_json
                .as_ref()
                .and_then(|json| json.get("message").and_then(serde_json::Value::as_str))
                .and_then(classify_server_message);
            return Err(XiaomiHttpStatusError {
                status: status.as_u16(),
                api_code,
                message_hint,
            }
            .into());
        }

        let plaintext = decrypt_response(&prepared.session_key, &encrypted)
            .context("decrypt Xiaomi response")?;
        serde_json::from_slice(&plaintext).context("parse Xiaomi response JSON")
    }
}

fn classify_server_message(message: &str) -> Option<&'static str> {
    let normalized = message.to_ascii_lowercase();
    if normalized.contains("too many")
        || normalized.contains("frequen")
        || normalized.contains("rate limit")
        || normalized.contains("limit exceeded")
        || normalized.contains("try again later")
        || normalized.contains("频繁")
        || normalized.contains("稍后")
        || normalized.contains("限流")
        || normalized.contains("请求次数")
    {
        Some("rate-limit")
    } else if normalized.contains("csr") {
        Some("certificate-csr")
    } else if normalized.contains("certificate")
        || normalized.contains("cert")
        || normalized.contains("证书")
    {
        if normalized.contains("already")
            || normalized.contains("exist")
            || normalized.contains("duplicate")
            || normalized.contains("已存在")
            || normalized.contains("重复")
        {
            Some("certificate-already-exists")
        } else if normalized.contains("expired") || normalized.contains("过期") {
            Some("certificate-expired")
        } else if normalized.contains("invalid")
            || normalized.contains("illegal")
            || normalized.contains("无效")
            || normalized.contains("非法")
        {
            Some("certificate-invalid")
        } else if normalized.contains("not found")
            || normalized.contains("missing")
            || normalized.contains("不存在")
            || normalized.contains("缺少")
        {
            Some("certificate-missing")
        } else if normalized.contains("permission")
            || normalized.contains("deny")
            || normalized.contains("forbidden")
            || normalized.contains("无权限")
            || normalized.contains("拒绝")
        {
            Some("certificate-denied")
        } else {
            Some("certificate-policy")
        }
    } else if normalized.contains("device id")
        || normalized.contains("deviceid")
        || normalized.contains("did")
        || normalized.contains("设备")
    {
        Some("device-identity")
    } else if normalized.contains("http2")
        || normalized.contains("protocol")
        || normalized.contains("algorithm")
        || normalized.contains("encrypt")
        || normalized.contains("decrypt")
        || normalized.contains("协议")
        || normalized.contains("加密")
    {
        Some("request-protocol")
    } else if normalized.contains("cuserid")
        || normalized.contains("c_user_id")
        || normalized.contains("user id")
        || normalized.contains("userid")
        || normalized.contains("uid")
        || normalized.contains("account")
    {
        Some("account-identity")
    } else if normalized.contains("service token")
        || normalized.contains("servicetoken")
        || normalized.contains("token")
        || normalized.contains("session")
        || normalized.contains("cookie")
        || normalized.contains("login")
        || normalized.contains("auth")
    {
        Some("account-token")
    } else if normalized.contains("signature") || normalized.contains("sign") {
        Some("request-signature")
    } else if normalized.contains("nonce") || normalized.contains("timestamp") {
        Some("request-time")
    } else if normalized.contains("permission")
        || normalized.contains("forbidden")
        || normalized.contains("access")
        || normalized.contains("deny")
        || normalized.contains("denied")
        || normalized.contains("verify")
    {
        Some("access-policy")
    } else if normalized.contains("parameter")
        || normalized.contains("argument")
        || normalized.contains("request")
        || normalized.contains("invalid")
        || normalized.contains("illegal")
    {
        Some("request-parameter")
    } else {
        None
    }
}

fn validate_path(path: &str) -> anyhow::Result<()> {
    if !path.starts_with("/app/") || path.contains('?') || path.contains('#') {
        bail!("invalid Xiaomi IDM endpoint path")
    }
    Ok(())
}

fn signature_path(path: &str) -> &str {
    // 小米 Java 客户端在签名时使用去掉开头 `/app` 前缀的路径，但仍向完整 `/app/...` URL 发送 POST。
    path.strip_prefix("/app").unwrap_or(path)
}

fn derive_session_key(auth: &PassportAuth, nonce: &[u8; 12]) -> anyhow::Result<[u8; 32]> {
    auth.validate()?;
    let security = BASE64
        .decode(&auth.ssecurity)
        .context("decode Xiaomi ssecurity")?;
    let mut digest = Sha256::new();
    digest.update(security);
    digest.update(nonce);
    Ok(digest.finalize().into())
}

fn encrypt_payload(
    session_key: &[u8; 32],
    iv: &[u8; 12],
    plaintext: &[u8],
) -> anyhow::Result<String> {
    let cipher = Aes256Gcm::new_from_slice(session_key)
        .map_err(|_| anyhow!("invalid Xiaomi AES session key"))?;
    let ciphertext_and_tag = cipher
        .encrypt(&Nonce::try_from(&iv[..]).expect("12-byte AES-GCM nonce"), plaintext)
        .map_err(|_| anyhow!("Xiaomi AES-GCM encryption failed"))?;
    let mut envelope = Vec::with_capacity(iv.len() + ciphertext_and_tag.len());
    envelope.extend_from_slice(iv);
    envelope.extend_from_slice(&ciphertext_and_tag);
    Ok(BASE64.encode(envelope))
}

fn decrypt_response(session_key: &[u8; 32], encoded: &[u8]) -> anyhow::Result<Vec<u8>> {
    let compact: Vec<u8> = encoded
        .iter()
        .copied()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    let envelope = BASE64
        .decode(compact)
        .context("decode Xiaomi response envelope")?;
    if envelope.len() < 12 + 16 {
        bail!("Xiaomi response envelope is too short")
    }
    let (iv, ciphertext_and_tag) = envelope.split_at(12);
    let cipher = Aes256Gcm::new_from_slice(session_key)
        .map_err(|_| anyhow!("invalid Xiaomi AES session key"))?;
    cipher
        .decrypt(&Nonce::try_from(&iv[..]).expect("12-byte AES-GCM nonce"), ciphertext_and_tag)
        .map_err(|_| anyhow!("Xiaomi AES-GCM authentication failed"))
}

fn prepare_request(
    auth: &PassportAuth,
    path: &str,
    plaintext: &[u8],
    profile: RequestProfile,
    entropy: &RequestEntropy,
) -> anyhow::Result<PreparedRequest> {
    validate_path(path)?;
    entropy.validate()?;
    let session_key = derive_session_key(auth, &entropy.nonce)?;
    let encrypted_data = encrypt_payload(&session_key, &entropy.iv, plaintext)?;
    let session_security = BASE64.encode(session_key);
    let signature_input = format!(
        "POST&{}&data={}&rc4_hash__={}&{}",
        signature_path(path),
        encrypted_data,
        entropy.rc4_hash,
        session_security
    );
    let signature = BASE64.encode(profile.signature(signature_input.as_bytes()));

    let mut headers = BTreeMap::new();
    headers.insert(
        "Cookie",
        format!(
            "cUserId={}; serviceToken={}",
            auth.c_user_id, auth.service_token
        ),
    );
    headers.insert("MIOT-ENCRYPT-ALGORITHM", "ENCRYPT-AES".to_string());
    match profile {
        RequestProfile::Certificate => {
            headers.insert("X-XIAOMI-PROTOCAL-FLAG", "PROTOCAL-HTTPS".to_string());
            headers.insert("X-XIAOMI-PROTOCAL-FLAG-CLI", "PROTOCAL-HTTP2".to_string());
        }
        #[cfg(target_os = "linux")]
        RequestProfile::DeviceManager => {
            headers.insert("SHA-ALGORITHM", "HASH-SHA256".to_string());
            headers.insert("X-Trace-Id", uuid::Uuid::new_v4().simple().to_string());
        }
    }

    let mut form = BTreeMap::new();
    form.insert("_nonce", BASE64.encode(entropy.nonce));
    form.insert("signature", signature);
    form.insert("rc4_hash__", entropy.rc4_hash.clone());
    form.insert("data", encrypted_data);

    Ok(PreparedRequest {
        headers,
        form,
        session_key,
    })
}

