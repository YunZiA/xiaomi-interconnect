//! 小米账号凭据刷新与 STS 会话处理。
//!
//! 参考: YuKongA/Updater-KMP LoginServiceImpl.kt
//!
//! clientSign = Base64(SHA1("nonce=$nonce&$ssecurity"))
pub const XIAOMI_ACCOUNT_SID: &str = "miconnect";

use anyhow::{bail, Context};
use reqwest::header::{HeaderMap, COOKIE, LOCATION, SET_COOKIE, USER_AGENT};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::collections::BTreeMap;
use std::time::Duration;

pub const ACCOUNT_URL: &str = "https://account.xiaomi.com";
const USER_AGENT_VALUE: &str =
    "Dalvik/2.1.0 (Linux; U; Android 16; 2509FPN0BC Build/BP2A.250605.031.A3)";

/// 登录凭证
#[derive(Clone, Serialize, Deserialize)]
pub struct ServiceToken {
    pub sid: String,
    pub service_token: String,
    pub user_id: String,
    pub c_user_id: String,
    pub ssecurity: String,
    pub pass_token: Option<String>,
    pub user_name: Option<String>,
}

/// Privacy-safe origin of the encrypted Xiaomi account identifier selected
/// during a service-token refresh. No identifier value is exposed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CUserIdSource {
    StsCookie,
    ServiceLoginJson,
    Preserved,
}

impl CUserIdSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StsCookie => "sts-cookie",
            Self::ServiceLoginJson => "service-login-json",
            Self::Preserved => "preserved",
        }
    }
}

/// Result of a credential refresh with only privacy-safe selection metadata.
pub struct RefreshTokenOutcome {
    pub token: ServiceToken,
    pub c_user_id_source: CUserIdSource,
    pub c_user_id_changed: bool,
}

struct StsCredential {
    service_token: String,
    c_user_id: Option<String>,
}

/// clientSign 计算: Base64(SHA1("nonce=$nonce&$ssecurity"))
pub fn client_sign(nonce: &str, ssecurity: &str) -> String {
    let input = format!("nonce={nonce}&{ssecurity}");
    let digest = Sha1::digest(input.as_bytes());
    base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &digest)
}

/// Refresh a Xiaomi `miconnect` service token with the account `passToken`.
///
/// A service token and `ssecurity` are one cryptographic pair. They must come
/// from the same `serviceLogin` exchange; mixing an earlier `serviceToken` with
/// a later `ssecurity` makes IDM return HTTP 401 / API code 11.
pub async fn refresh_token(token: &ServiceToken) -> anyhow::Result<ServiceToken> {
    Ok(refresh_token_with_report(token).await?.token)
}

/// Refresh a Xiaomi credential and report which non-secret source supplied the
/// encrypted account identifier. The STS cookie is authoritative because this
/// is the value Android obtains from AccountManager's `encrypted_user_id`.
pub async fn refresh_token_with_report(
    token: &ServiceToken,
) -> anyhow::Result<RefreshTokenOutcome> {
    let pass_token = token
        .pass_token
        .as_deref()
        .filter(|value| !value.is_empty())
        .context("Xiaomi passToken is unavailable")?;
    if token.user_id.is_empty() || token.sid != XIAOMI_ACCOUNT_SID {
        bail!("invalid Xiaomi credential refresh input")
    }

    let client = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20))
        .build()
        .context("build Xiaomi account refresh client")?;

    let response = client
        .get(format!("{ACCOUNT_URL}/pass/serviceLogin"))
        .query(&[
            ("sid", token.sid.as_str()),
            ("_json", "true"),
            ("_locale", "zh_CN"),
        ])
        .header(
            COOKIE,
            format!("passToken={pass_token};userId={}", token.user_id),
        )
        .header(USER_AGENT, USER_AGENT_VALUE)
        .send()
        .await
        .context("request Xiaomi service-login refresh")?;
    let status = response.status();
    let login_cookies = extract_cookies(response.headers());
    let extension_pragma = extract_extension_pragma(response.headers());
    let body = response
        .bytes()
        .await
        .context("read Xiaomi service-login refresh response")?;
    if !status.is_success() {
        bail!(
            "Xiaomi service-login refresh HTTP status {}",
            status.as_u16()
        )
    }

    let json = parse_account_response(&body).context("parse Xiaomi service-login refresh")?;
    if json.get("result").and_then(serde_json::Value::as_str) != Some("ok") {
        let code = json
            .get("code")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(-1);
        bail!("Xiaomi service-login refresh returned code {code}")
    }

    let ssecurity = optional_json_string(&json, "ssecurity")
        .or_else(|| {
            extension_pragma
                .as_ref()
                .and_then(|pragma| optional_json_string(pragma, "ssecurity"))
        })
        .context("Xiaomi response is missing ssecurity")?;
    let nonce = optional_json_string(&json, "nonce")
        .or_else(|| {
            extension_pragma
                .as_ref()
                .and_then(|pragma| optional_json_string(pragma, "nonce"))
        })
        .context("Xiaomi response is missing nonce")?;
    let location = required_json_string(&json, "location")?;
    let signed_location = signed_service_url(&location, &nonce, &ssecurity)?;
    let sts = follow_service_login_location(&client, &token.sid, signed_location).await?;
    let login_c_user_id = optional_json_string(&json, "cUserId")
        .or_else(|| {
            extension_pragma
                .as_ref()
                .and_then(|pragma| optional_json_string(pragma, "cUserId"))
        })
        .or_else(|| login_cookies.get("cUserId").cloned());
    let (c_user_id, c_user_id_source) = select_c_user_id(
        sts.c_user_id,
        login_c_user_id,
        &token.c_user_id,
    )?;
    let c_user_id_changed = c_user_id != token.c_user_id;

    let refreshed = ServiceToken {
        sid: token.sid.clone(),
        service_token: sts.service_token,
        user_id: optional_json_string(&json, "userId")
            .or_else(|| login_cookies.get("userId").cloned())
            .unwrap_or_else(|| token.user_id.clone()),
        c_user_id,
        ssecurity,
        pass_token: optional_json_string(&json, "passToken")
            .or_else(|| login_cookies.get("passToken").cloned())
            .or_else(|| token.pass_token.clone()),
        user_name: token.user_name.clone(),
    };
    if refreshed.user_id.is_empty()
        || refreshed.c_user_id.is_empty()
        || refreshed.service_token.is_empty()
        || refreshed.ssecurity.is_empty()
    {
        bail!("Xiaomi service-login refresh returned an incomplete credential")
    }
    if refreshed.user_id != token.user_id {
        bail!("Xiaomi service-login refresh returned a different account")
    }
    Ok(RefreshTokenOutcome {
        token: refreshed,
        c_user_id_source,
        c_user_id_changed,
    })
}

fn select_c_user_id(
    sts_cookie: Option<String>,
    service_login_json: Option<String>,
    preserved: &str,
) -> anyhow::Result<(String, CUserIdSource)> {
    if let Some(value) = sts_cookie.filter(|value| !value.is_empty()) {
        return Ok((value, CUserIdSource::StsCookie));
    }
    if let Some(value) = service_login_json.filter(|value| !value.is_empty()) {
        return Ok((value, CUserIdSource::ServiceLoginJson));
    }
    if !preserved.is_empty() {
        return Ok((preserved.to_owned(), CUserIdSource::Preserved));
    }
    bail!("Xiaomi service-login refresh did not provide cUserId")
}

fn parse_account_response(body: &[u8]) -> anyhow::Result<serde_json::Value> {
    const PREFIX: &[u8] = b"&&&START&&&";
    let body = body.strip_prefix(PREFIX).unwrap_or(body);
    serde_json::from_slice(body).context("parse Xiaomi account JSON")
}

fn required_json_string(json: &serde_json::Value, field: &str) -> anyhow::Result<String> {
    optional_json_string(json, field).with_context(|| format!("Xiaomi response is missing {field}"))
}

fn optional_json_string(json: &serde_json::Value, field: &str) -> Option<String> {
    match json.get(field)? {
        serde_json::Value::String(value) if !value.is_empty() => Some(value.clone()),
        // Xiaomi account responses commonly encode nonce (and occasionally
        // userId) as a JSON integer, while other deployments return strings.
        serde_json::Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn signed_service_url(
    location: &str,
    nonce: &str,
    ssecurity: &str,
) -> anyhow::Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(location).context("parse Xiaomi STS location")?;
    validate_account_redirect(&url)?;
    let sign = client_sign(nonce, ssecurity);
    url.query_pairs_mut()
        .append_pair("clientSign", &sign)
        .append_pair("_userIdNeedEncrypt", "true");
    Ok(url)
}

fn validate_account_redirect(url: &reqwest::Url) -> anyhow::Result<()> {
    let allowed = url.scheme() == "https"
        && matches!(
            url.host_str(),
            Some("account.xiaomi.com" | "sts-idm.api.io.mi.com")
        );
    if !allowed {
        bail!("refuse non-Xiaomi account redirect")
    }
    Ok(())
}

async fn follow_service_login_location(
    client: &reqwest::Client,
    sid: &str,
    mut url: reqwest::Url,
) -> anyhow::Result<StsCredential> {
    const MAX_REDIRECTS: usize = 5;
    let mut cookies = BTreeMap::<String, String>::new();

    for redirect_count in 0..=MAX_REDIRECTS {
        validate_account_redirect(&url)?;
        let mut request = client.get(url.clone()).header(USER_AGENT, USER_AGENT_VALUE);
        if !cookies.is_empty() {
            request = request.header(COOKIE, cookie_header(&cookies));
        }
        let response = request
            .send()
            .await
            .context("request Xiaomi STS service token")?;
        absorb_set_cookies(response.headers(), &mut cookies);
        let status = response.status();

        if status.is_redirection() {
            if redirect_count == MAX_REDIRECTS {
                bail!("Xiaomi STS redirect limit exceeded")
            }
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .context("Xiaomi STS redirect is missing Location")?;
            url = url.join(location).context("resolve Xiaomi STS redirect")?;
            continue;
        }

        if !status.is_success() {
            bail!("Xiaomi STS HTTP status {}", status.as_u16())
        }
        let service_token = cookies
            .remove(&format!("{sid}_serviceToken"))
            .filter(|value| !value.is_empty())
            .or_else(|| cookies.remove("serviceToken").filter(|value| !value.is_empty()))
            .context("Xiaomi STS response did not set serviceToken")?;
        let c_user_id = cookies.remove("cUserId").filter(|value| !value.is_empty());
        return Ok(StsCredential {
            service_token,
            c_user_id,
        });
    }

    bail!("Xiaomi STS request did not complete")
}

fn extract_cookies(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut cookies = BTreeMap::new();
    absorb_set_cookies(headers, &mut cookies);
    cookies
}

fn extract_extension_pragma(headers: &HeaderMap) -> Option<serde_json::Value> {
    let value = headers
        .get("extension-pragma")
        .or_else(|| headers.get("Extension-Pragma"))?;
    let text = value.to_str().ok()?;
    serde_json::from_str(text).ok()
}

fn absorb_set_cookies(headers: &HeaderMap, cookies: &mut BTreeMap<String, String>) {
    for value in headers.get_all(SET_COOKIE) {
        let Ok(value) = value.to_str() else {
            continue;
        };
        let pair = value.split(';').next().unwrap_or("").trim();
        let Some((name, value)) = pair.split_once('=') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let value = value.trim();
        if value.is_empty() {
            cookies.remove(name);
        } else {
            cookies.insert(name.to_string(), value.to_string());
        }
    }
}

fn cookie_header(cookies: &BTreeMap<String, String>) -> String {
    cookies
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_client_sign() {
        let sign = client_sign("test_nonce", "test_ssecurity");
        assert!(!sign.is_empty());
    }

    #[test]
    fn signed_service_url_percent_encodes_client_sign() {
        let url = signed_service_url(
            "https://sts-idm.api.io.mi.com/sts?sid=miconnect",
            "nonce",
            "security",
        )
        .unwrap();
        let query: BTreeMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(query["sid"], "miconnect");
        assert_eq!(query["clientSign"], client_sign("nonce", "security"));
        assert_eq!(query["_userIdNeedEncrypt"], "true");
    }

    #[test]
    fn account_redirect_allowlist_is_exact() {
        assert!(validate_account_redirect(
            &reqwest::Url::parse("https://sts-idm.api.io.mi.com/sts").unwrap()
        )
        .is_ok());
        assert!(validate_account_redirect(
            &reqwest::Url::parse("https://sts-idm.api.io.mi.com.evil.example/sts").unwrap()
        )
        .is_err());
        assert!(validate_account_redirect(
            &reqwest::Url::parse("http://sts-idm.api.io.mi.com/sts").unwrap()
        )
        .is_err());
    }

    #[test]
    fn set_cookie_parser_preserves_base64_padding() {
        let mut headers = HeaderMap::new();
        headers.append(
            SET_COOKIE,
            "serviceToken=abc+/==; Domain=.io.mi.com; Path=/"
                .parse()
                .unwrap(),
        );
        headers.append(SET_COOKIE, "cUserId=encrypted; Path=/".parse().unwrap());
        let mut cookies = BTreeMap::new();
        absorb_set_cookies(&headers, &mut cookies);
        assert_eq!(cookies["serviceToken"], "abc+/==");
        assert_eq!(cookies["cUserId"], "encrypted");
    }

    #[test]
    fn encrypted_user_id_prefers_sts_cookie_then_login_json_then_preserved() {
        let (value, source) =
            select_c_user_id(Some("from-sts".into()), Some("from-json".into()), "old").unwrap();
        assert_eq!(value, "from-sts");
        assert_eq!(source, CUserIdSource::StsCookie);

        let (value, source) = select_c_user_id(None, Some("from-json".into()), "old").unwrap();
        assert_eq!(value, "from-json");
        assert_eq!(source, CUserIdSource::ServiceLoginJson);

        let (value, source) = select_c_user_id(None, None, "old").unwrap();
        assert_eq!(value, "old");
        assert_eq!(source, CUserIdSource::Preserved);
        assert!(select_c_user_id(None, None, "").is_err());
    }

    #[test]
    fn account_scalar_parser_accepts_string_and_numeric_fields() {
        let json = serde_json::json!({
            "nonce": 1234567890123_i64,
            "userId": "10001",
            "empty": "",
            "boolean": true,
        });
        assert_eq!(
            optional_json_string(&json, "nonce").as_deref(),
            Some("1234567890123")
        );
        assert_eq!(
            optional_json_string(&json, "userId").as_deref(),
            Some("10001")
        );
        assert_eq!(optional_json_string(&json, "empty"), None);
        assert_eq!(optional_json_string(&json, "boolean"), None);
    }

    #[test]
    fn extracts_extension_pragma_and_cookies_from_headers() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "Extension-Pragma",
            r#"{"ssecurity":"sec==","nonce":99,"cUserId":"pragma-c"}"#
                .parse()
                .unwrap(),
        );
        headers.append(
            SET_COOKIE,
            "miconnect_serviceToken=sid-tok; Path=/".parse().unwrap(),
        );
        let pragma = extract_extension_pragma(&headers).unwrap();
        assert_eq!(optional_json_string(&pragma, "ssecurity").as_deref(), Some("sec=="));
        assert_eq!(optional_json_string(&pragma, "nonce").as_deref(), Some("99"));
        let cookies = extract_cookies(&headers);
        assert_eq!(cookies["miconnect_serviceToken"], "sid-tok");
    }
}

impl crate::host::credential_vault::StoredCredential for ServiceToken {
    fn is_valid_credential(&self) -> bool {
        self.sid == XIAOMI_ACCOUNT_SID
            && !self.user_id.is_empty()
            && !self.c_user_id.is_empty()
            && !self.ssecurity.is_empty()
            && !self.service_token.is_empty()
    }
}
