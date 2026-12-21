//! Xiaomi `idm.api.io.mi.com` encrypted form transport.
//!
//! This is the wire format used by the Mi Connect certificate and Lyra device
//! manager endpoints.  It is deliberately kept separate from the higher-level
//! clients so that all requests share the same nonce/session-key/AES-GCM rules.
//! Account secrets and derived session keys are never exposed through `Debug`
//! or tracing.

use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes256Gcm, Nonce,
};
use anyhow::{anyhow, bail, Context};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use rand::{rngs::OsRng, Rng, RngCore};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;

const ONLINE_HOST: &str = "https://idm.api.io.mi.com";
const ALPHANUMERIC: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

/// Xiaomi Passport credentials for the `miconnect` SID.
///
/// Do not derive `Debug`: every field except `user_id` is authentication data.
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
    /// Certificate service: SHA-1 signature and Xiaomi protocol headers.
    Certificate,
    /// Lyra device manager: SHA-256 signature and `SHA-ALGORITHM` header.
    DeviceManager,
}

impl RequestProfile {
    fn signature(&self, input: &[u8]) -> Vec<u8> {
        match self {
            Self::Certificate => Sha1::digest(input).to_vec(),
            Self::DeviceManager => Sha256::digest(input).to_vec(),
        }
    }
}

/// Random material injected into one request.  Public only to support
/// deterministic protocol tests; production callers should use `random()`.
#[derive(Clone)]
pub struct RequestEntropy {
    pub nonce: [u8; 12],
    pub iv: [u8; 12],
    pub rc4_hash: String,
}

impl RequestEntropy {
    pub fn random() -> Self {
        let mut nonce = [0u8; 12];
        OsRng.fill_bytes(&mut nonce[..8]);
        let minute = (chrono::Utc::now().timestamp() / 60) as u32;
        nonce[8..].copy_from_slice(&minute.to_be_bytes());

        let mut iv = [0u8; 12];
        OsRng.fill_bytes(&mut iv);

        let mut rng = OsRng;
        let rc4_hash: String = (0..10)
            .map(|_| ALPHANUMERIC[rng.gen_range(0..ALPHANUMERIC.len())] as char)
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

/// Fully prepared request.  It intentionally has no `Debug` implementation
/// because the headers and form contain account credentials.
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

/// Xiaomi's clients refresh the miconnect service token for these server-side
/// authentication failures: token invalid (2), token expired (3), and request
/// signature invalid (11). Code 11 can also mean that `serviceToken` and
/// `ssecurity` came from different login exchanges.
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
            client: reqwest::Client::builder()
                .https_only(true)
                .connect_timeout(std::time::Duration::from_secs(10))
                .timeout(std::time::Duration::from_secs(10))
                // The Continuity APK uses OkHttp 4.9.3 and advertises the
                // certificate route as PROTOCAL-HTTP2. Keep both the visible
                // client identity and ALPN capability aligned with it.
                .user_agent("okhttp/4.9.3")
                .build()
                .context("build Xiaomi HTTP client")?,
            host: ONLINE_HOST.to_string(),
        })
    }

    #[cfg(test)]
    fn with_host(host: impl Into<String>) -> anyhow::Result<Self> {
        Ok(Self {
            client: reqwest::Client::builder()
                .build()
                .context("build test HTTP client")?,
            host: host.into(),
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
            // Xiaomi returns a small plaintext JSON object for authentication
            // failures. Mirror the APK by reading only its numeric `code`; do
            // not surface the body, message, account data, or request secrets.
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
    // Xiaomi's Java client signs the request path after removing the first
    // literal `/app`, while still POSTing to the full `/app/...` URL.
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
        .encrypt(Nonce::from_slice(iv), plaintext)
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
        .decrypt(Nonce::from_slice(iv), ciphertext_and_tag)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn auth() -> PassportAuth {
        PassportAuth {
            c_user_id: "c-user".into(),
            ssecurity: BASE64.encode((0u8..32).collect::<Vec<_>>()),
            service_token: "service-token".into(),
            user_id: "123456".into(),
        }
    }

    fn entropy() -> RequestEntropy {
        RequestEntropy {
            nonce: [
                0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x01, 0x02, 0x03, 0x04,
            ],
            iv: [
                0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xab,
            ],
            rc4_hash: "Ab3xYz901Q".into(),
        }
    }

    #[test]
    fn deterministic_certificate_vector_matches_java_algorithm() {
        let prepared = prepare_request(
            &auth(),
            "/app/appgateway/miot/miconnect_server/MiconnectService/common/lv2Cert",
            br#"{}"#,
            RequestProfile::Certificate,
            &entropy(),
        )
        .unwrap();

        assert_eq!(
            hex::encode(prepared.session_key),
            "fe1d1c87f670c800b8f85582596c7f9a8cc54aa8a916fae242c74153b67e4cc4"
        );
        assert_eq!(
            prepared.form["data"],
            "oKGio6SlpqeoqaqryJjmqlyVlX35UmN5ZRRCipnO"
        );
        assert_eq!(prepared.form["signature"], "kv0+q/l3lA1z7W1Pw62rY/0xzbs=");
        assert_eq!(prepared.form["_nonce"], "EBESExQVFhcBAgME");
        assert_eq!(prepared.headers["X-XIAOMI-PROTOCAL-FLAG"], "PROTOCAL-HTTPS");
        assert!(!prepared.headers.contains_key("SHA-ALGORITHM"));
    }

    #[test]
    fn deterministic_device_manager_vector_uses_sha256_signature() {
        let prepared = prepare_request(
            &auth(),
            "/app/appgateway/miot/miconnect_server/MiconnectService/dm/lyra/pullDeviceInfo",
            br#"{\"bizCode\":1}"#,
            RequestProfile::DeviceManager,
            &entropy(),
        )
        .unwrap();

        assert_eq!(
            prepared.form["signature"],
            "vsnwP55LLJt/xyPZly1yYZzKslF/DhGZZ8QZoIHZ41k="
        );
        assert_eq!(prepared.headers["SHA-ALGORITHM"], "HASH-SHA256");
        assert_eq!(prepared.headers["X-Trace-Id"].len(), 32);
        assert!(!prepared.headers.contains_key("X-XIAOMI-PROTOCAL-FLAG"));
    }

    #[test]
    fn decrypt_accepts_mime_base64_whitespace() {
        let prepared = prepare_request(
            &auth(),
            "/app/appgateway/miot/miconnect_server/MiconnectService/common/lv2Cert",
            b"payload",
            RequestProfile::Certificate,
            &entropy(),
        )
        .unwrap();
        let encoded = encrypt_payload(&prepared.session_key, &entropy().iv, b"response").unwrap();
        let wrapped = format!("{}\n{}", &encoded[..12], &encoded[12..]);
        assert_eq!(
            decrypt_response(&prepared.session_key, wrapped.as_bytes()).unwrap(),
            b"response"
        );
    }

    #[test]
    fn path_must_be_full_app_path() {
        assert!(prepare_request(
            &auth(),
            "/appgateway/not-full",
            b"{}",
            RequestProfile::Certificate,
            &entropy(),
        )
        .is_err());
    }

    #[test]
    fn client_can_be_constructed_for_tests() {
        XiaomiHttpClient::with_host("http://127.0.0.1:1").unwrap();
    }

    #[test]
    fn classifies_only_known_401_auth_failures_as_refreshable() {
        for code in [2, 3, 11] {
            let error = anyhow::Error::new(XiaomiHttpStatusError {
                status: 401,
                api_code: Some(code),
                message_hint: None,
            })
            .context("outer request stage");
            assert!(is_refreshable_auth_error(&error));
        }

        for (status, code) in [(400, Some(11)), (401, Some(7)), (500, None)] {
            let error = anyhow::Error::new(XiaomiHttpStatusError {
                status,
                api_code: code,
                message_hint: None,
            });
            assert!(!is_refreshable_auth_error(&error));
        }
    }
}
