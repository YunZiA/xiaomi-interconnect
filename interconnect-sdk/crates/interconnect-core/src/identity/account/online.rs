//! 在线账号凭据刷新，与本地证书验证分离。

use super::{client_sign, ServiceToken, XIAOMI_ACCOUNT_SID};
use anyhow::{bail, Context};
use reqwest::header::{HeaderMap, COOKIE, LOCATION, SET_COOKIE, USER_AGENT};
use std::collections::BTreeMap;
use std::time::Duration;

pub const ACCOUNT_URL: &str = "https://account.xiaomi.com";
const USER_AGENT_VALUE: &str =
    "Dalvik/2.1.0 (Linux; U; Android 16; 2509FPN0BC Build/BP2A.250605.031.A3)";

/// 凭据刷新过程中所选加密小米账号标识的脱敏来源，不暴露任何标识值。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CUserIdSource {
    StsCookie,
    ServiceLoginJson,
    Preserved,
}

impl CUserIdSource {
#[cfg(target_os = "linux")]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StsCookie => "sts-cookie",
            Self::ServiceLoginJson => "service-login-json",
            Self::Preserved => "preserved",
        }
    }
}

/// 仅含脱敏选择元数据的凭据刷新结果。
pub struct RefreshTokenOutcome {
    pub token: ServiceToken,
}

struct StsCredential {
    service_token: String,
    c_user_id: Option<String>,
}

/// 使用账号 `passToken` 刷新小米 `miconnect` 服务令牌。
///
/// `serviceToken` 与 `ssecurity` 构成密码学配对，必须来自同一次 `serviceLogin` 交换；
/// 混用旧 `serviceToken` 与新 `ssecurity` 会导致 IDM 返回 HTTP 401 / API code 11。
pub async fn refresh_token(token: &ServiceToken) -> anyhow::Result<ServiceToken> {
    Ok(refresh_token_with_report(token).await?.token)
}

/// 刷新小米凭据并记录由哪个非敏感来源提供了加密账号标识。
/// STS Cookie 为权威来源，因为这与 Android 从 AccountManager 读取 `encrypted_user_id` 一致。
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

    let client = crate::util::tls::client_builder()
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
    let (c_user_id, _c_user_id_source) = select_c_user_id(
        sts.c_user_id,
        login_c_user_id,
        &token.c_user_id,
    )?;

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
    Ok(RefreshTokenOutcome { token: refreshed })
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
        // 小米账号响应通常将 nonce（偶尔包括 userId）编码为 JSON 整数，而部分环境返回字符串。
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
