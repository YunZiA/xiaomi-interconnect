use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use base64::Engine;
use reqwest::header::{COOKIE, HeaderMap, LOCATION, SET_COOKIE, USER_AGENT};
use serde_json::Value;
use sha1::{Digest, Sha1};

use crate::continuity::identity::account::client_sign;

#[path = "saved_login.rs"]
mod saved_login;
pub use saved_login::{load_saved_login_credentials, load_saved_login_metadata, migrate_saved_login, save_login_credentials};

/// 纯 Rust 实现的 RFC 1321 MD5，用于小米账号 `serviceLoginAuth2` 登录密码哈希。
fn md5_hex_upper(input: &[u8]) -> String {
    crate::host::legacy_digest::md5_hex_upper(input)
}

#[derive(Clone, Debug)]
pub struct XiaomiLoginCredential {
    pub user_id: String,
    pub service_token: String,
    pub c_user_id: String,
    pub ssecurity: String,
    pub pass_token: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerifyChannel {
    Sms,
    Email,
}

impl VerifyChannel {
    fn flag(self) -> &'static str {
        match self {
            Self::Sms => "4",
            Self::Email => "8",
        }
    }
}

#[derive(Clone, Debug)]
pub enum LoginStepOutcome {
    Authenticated(XiaomiLoginCredential),

    CodeSent {
        cooldown_secs: u32,
        rate_limited: bool,
    },
}

/// 小米 Passport 登录流程的稳定错误分类。
///
/// 不携带账号、密码、Cookie、URL 或原始响应正文，避免敏感信息透传至界面层。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassportLoginError {
    /// 账号不存在或账号密码不匹配（如 Passport `70016` / `20003` / `70002`）。
    InvalidCredentials,
    /// 服务端要求图形验证码（如 `87001` 或返回 `captchaUrl`）。
    CaptchaRequired,
    /// 尝试次数过多或触发频率限制（如 `70022` / `20024`）。
    RateLimited,
    /// 账号未配置可用的短信或邮箱二次验证通道。
    NoVerifyChannel,
    /// 二次验证码发送失败。
    SendCodeFailed,
    /// 二次验证码错误或已过期。
    InvalidVerificationCode,
    /// 无法建立到小米账号服务的网络连接。
    NetworkUnavailable,
    /// 请求小米账号服务超时。
    Timeout,
    /// 小米账号服务响应异常、非 2xx 或跳转异常。
    ServiceUnavailable,
    /// STS 授权令牌签发未完成。
    StsFailed,
    /// 获取扫码登录二维码失败。
    QrCreateFailed,
    /// 扫码登录二维码已过期失效。
    QrExpired,
    /// 用户在手机端取消了扫码登录。
    QrCancelled,
    /// 扫码登录后服务端要求安全验证，需改用密码登录。
    QrVerificationRequired,
}

impl std::fmt::Display for PassportLoginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidCredentials => "账号或密码不正确，请检查后重试",
            Self::CaptchaRequired => "登录触发图形验证码，请稍后重试或先在网页端确认",
            Self::RateLimited => "尝试过于频繁，请稍后再试",
            Self::NoVerifyChannel => "该账号未开启可用的短信或邮箱二次验证",
            Self::SendCodeFailed => "验证码发送失败，请稍后重试",
            Self::InvalidVerificationCode => "验证码错误或已过期，请核对后重试",
            Self::NetworkUnavailable => "无法连接小米账号服务，请检查网络后重试",
            Self::Timeout => "操作超时，请重试",
            Self::ServiceUnavailable => "小米账号服务暂不可用，请稍后重试",
            Self::StsFailed => "未能完成小米账号授权，请稍后重试",
            Self::QrCreateFailed => "二维码获取失败，请检查网络后重试",
            Self::QrExpired => "二维码已失效，请刷新后重试",
            Self::QrCancelled => "已在手机端取消扫码登录，请重新扫码",
            Self::QrVerificationRequired => "当前账号需完成安全验证，请使用密码登录",
        })
    }
}

impl std::error::Error for PassportLoginError {}

/// 解析小米 Passport 接口响应：校验 2xx 状态码、剥离 `&&&START&&&` 前缀并反序列化 JSON。
pub(super) fn parse_passport_json(status: u16, body: &str) -> Result<Value, PassportLoginError> {
    if !(200..300).contains(&status) {
        tracing::warn!(status, "小米账号服务返回非 2xx 状态");
        return Err(PassportLoginError::ServiceUnavailable);
    }
    let trimmed = body.trim().strip_prefix("&&&START&&&").unwrap_or(body.trim());
    serde_json::from_str(trimmed).map_err(|_| {
        tracing::warn!("解析小米账号响应数据失败");
        PassportLoginError::ServiceUnavailable
    })
}

/// 从 Passport JSON 中提取规范化的 `code` 字符串，兼容整型与字符串格式。
pub(super) fn json_code_string(json: &Value) -> Option<String> {
    json.get("code")
        .and_then(|v| {
            v.as_i64()
                .map(|n| n.to_string())
                .or_else(|| v.as_str().map(|s| s.trim().to_owned()))
        })
        .filter(|s| !s.is_empty())
}

/// 判断 Passport JSON 中指定键是否为非空且非 `"null"` 的 URL 字符串。
pub(super) fn has_non_empty_url(json: &Value, key: &str) -> bool {
    json.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|s| !s.is_empty() && !s.eq_ignore_ascii_case("null"))
}

/// 从响应头的 `Set-Cookie` 中吸收 Cookie；值为空或 `EXPIRED` 时移除对应键。
pub(super) fn absorb_set_cookies(headers: &HeaderMap, jar: &mut BTreeMap<String, String>) {
    for value in headers.get_all(SET_COOKIE) {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        let pair = raw.split(';').next().unwrap_or("").trim();
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        let k = k.trim();
        let v = v.trim();
        if k.is_empty() {
            continue;
        }
        if v.is_empty() || v == "EXPIRED" {
            jar.remove(k);
        } else {
            jar.insert(k.to_owned(), v.to_owned());
        }
    }
}

/// 将 Cookie 映射格式化为 HTTP `Cookie` 请求头值。
pub(super) fn format_cookie_header(jar: &BTreeMap<String, String>) -> String {
    jar.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn classify_service_login_failure(json: &Value) -> PassportLoginError {
    let code = json_code_string(json);
    let has_captcha = has_non_empty_url(json, "captchaUrl");
    match code.as_deref() {
        Some("87001") => PassportLoginError::CaptchaRequired,
        Some("70016" | "20003" | "70002") => PassportLoginError::InvalidCredentials,
        Some("70022" | "20024") => PassportLoginError::RateLimited,
        _ if has_captcha => PassportLoginError::CaptchaRequired,
        Some(other) if other != "0" => {
            tracing::warn!(code = other, "小米 Passport 登录返回未单独分类的错误码");
            PassportLoginError::InvalidCredentials
        }
        _ => PassportLoginError::InvalidCredentials,
    }
}

fn classify_send_code_response(json: &Value) -> Result<LoginStepOutcome, PassportLoginError> {
    let code = json_code_string(json).unwrap_or_default();
    let wt = json
        .get("data")
        .and_then(|d| d.get("wt"))
        .and_then(Value::as_u64)
        .map(|n| n as u32);
    if code == "0" {
        Ok(LoginStepOutcome::CodeSent {
            cooldown_secs: wt.unwrap_or(60).clamp(30, 240),
            rate_limited: false,
        })
    } else if code == "20024" || code == "70022" {
        Ok(LoginStepOutcome::CodeSent {
            cooldown_secs: wt.unwrap_or(60).clamp(5, 240),
            rate_limited: true,
        })
    } else {
        tracing::warn!(code = %code, "小米账号发送二次验证码失败");
        Err(PassportLoginError::SendCodeFailed)
    }
}

fn check_verify_code_response(json: &Value) -> Result<(), PassportLoginError> {
    let code = json_code_string(json).unwrap_or_default();
    if code == "0" {
        Ok(())
    } else if code == "20024" || code == "70022" {
        tracing::warn!(code = %code, "小米账号二次验证码校验触发频率限制");
        Err(PassportLoginError::RateLimited)
    } else {
        tracing::warn!(code = %code, "小米账号二次验证码校验失败");
        Err(PassportLoginError::InvalidVerificationCode)
    }
}

#[derive(Clone, Default)]
pub struct PassportLoginSession {
    cookies: BTreeMap<String, String>,
    account: String,
    password_hash: String,
    context: String,
    pub channel: Option<VerifyChannel>,
}

pub const PASSPORT_UA: &str =
    "Dalvik/2.1.0 (Linux; U; Android 16; 2509FPN0BC Build/BP2A.250605.031.A3)";

impl PassportLoginSession {
    pub fn new() -> Self {
        Self::default()
    }

    fn retain_cookies(&mut self, headers: &HeaderMap) {
        absorb_set_cookies(headers, &mut self.cookies);
    }

    fn cookie_header(&self) -> String {
        format_cookie_header(&self.cookies)
    }

    async fn send_request(
        &mut self,
        client: &reqwest::Client,
        mut is_post: bool,
        mut url: reqwest::Url,
        mut form: Option<Vec<(String, String)>>,
    ) -> Result<(u16, String), PassportLoginError> {
        for _ in 0..=5 {
            let host = url.host_str().unwrap_or("");
            if url.scheme() != "https"
                || (host != "account.xiaomi.com" && host != "sts-idm.api.io.mi.com")
            {
                tracing::warn!("账号服务返回了不受信任的验证地址");
                return Err(PassportLoginError::ServiceUnavailable);
            }
            let mut req = if is_post {
                client.post(url.clone())
            } else {
                client.get(url.clone())
            };
            req = req.header(USER_AGENT, PASSPORT_UA);
            if !self.cookies.is_empty() {
                req = req.header(COOKIE, self.cookie_header());
            }
            if is_post {
                if let Some(ref f) = form {
                    req = req.form(f);
                }
            }
            let resp = req.send().await.map_err(|error| {
                if error.is_timeout() {
                    PassportLoginError::Timeout
                } else {
                    tracing::warn!(
                        is_connect = error.is_connect(),
                        status = ?error.status().map(|s| s.as_u16()),
                        "连接小米账号服务失败"
                    );
                    PassportLoginError::NetworkUnavailable
                }
            })?;
            let status = resp.status();
            self.retain_cookies(resp.headers());
            let loc = resp
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let body = resp.text().await.unwrap_or_default();
            if status.is_redirection() {
                if let Some(loc_str) = loc.filter(|s| !s.is_empty()) {
                    url = url.join(&loc_str).map_err(|_| {
                        tracing::warn!("解析小米账号验证跳转地址失败");
                        PassportLoginError::ServiceUnavailable
                    })?;
                    if status.as_u16() == 303
                        || ((status.as_u16() == 301 || status.as_u16() == 302) && is_post)
                    {
                        is_post = false;
                        form = None;
                    }
                    continue;
                }
            }
            return Ok((status.as_u16(), body));
        }
        tracing::warn!("账号验证跳转次数过多");
        Err(PassportLoginError::ServiceUnavailable)
    }

    fn parse_passport_json(status: u16, body: &str) -> Result<Value, PassportLoginError> {
        parse_passport_json(status, body)
    }

    pub fn login_blocking(
        &mut self,
        account: &str,
        password: &str,
    ) -> Result<LoginStepOutcome, PassportLoginError> {
        crate::host::async_rt::block_on_borrowed(self.login_async(account, password))
    }

    pub fn send_code_blocking(&mut self) -> Result<LoginStepOutcome, PassportLoginError> {
        crate::host::async_rt::block_on_borrowed(self.send_code_async())
    }

    pub fn verify_code_blocking(
        &mut self,
        code: &str,
    ) -> Result<LoginStepOutcome, PassportLoginError> {
        crate::host::async_rt::block_on_borrowed(self.verify_code_async(code))
    }

    async fn build_client() -> Result<reqwest::Client, PassportLoginError> {
        crate::host::tls::client_builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(|_| {
                tracing::warn!("创建小米账号 HTTP 客户端失败");
                PassportLoginError::NetworkUnavailable
            })
    }

    async fn password_login_exchange(
        &mut self,
        client: &reqwest::Client,
    ) -> Result<Value, PassportLoginError> {
        let url = reqwest::Url::parse("https://account.xiaomi.com/pass/serviceLoginAuth2")
            .map_err(|_| PassportLoginError::ServiceUnavailable)?;
        let form = vec![
            ("sid".to_owned(), "miconnect".to_owned()),
            ("hash".to_owned(), self.password_hash.clone()),
            ("user".to_owned(), self.account.clone()),
            ("_json".to_owned(), "true".to_owned()),
            ("_locale".to_owned(), "zh_CN".to_owned()),
        ];
        let (status, body) = self.send_request(client, true, url, Some(form)).await?;
        Self::parse_passport_json(status, &body)
    }

    async fn login_async(
        &mut self,
        account: &str,
        password: &str,
    ) -> Result<LoginStepOutcome, PassportLoginError> {
        self.cookies.clear();
        self.context.clear();
        self.account = account.trim().to_owned();
        self.password_hash = md5_hex_upper(password.as_bytes());

        let client = Self::build_client().await?;
        let json = self.password_login_exchange(&client).await?;

        if has_non_empty_url(&json, "notificationUrl") {
            let notify = json
                .get("notificationUrl")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            let notify_url = reqwest::Url::parse(notify).map_err(|_| {
                tracing::warn!("解析安全验证地址失败");
                PassportLoginError::ServiceUnavailable
            })?;
            for (k, v) in notify_url.query_pairs() {
                if k == "context" {
                    self.context = v.into_owned();
                }
            }
            let (status, _) = self.send_request(&client, false, notify_url, None).await?;
            if !(200..300).contains(&status) {
                tracing::warn!(status, "启动小米账号安全验证返回非 2xx 状态");
                return Err(PassportLoginError::ServiceUnavailable);
            }
            let mut list_url = reqwest::Url::parse("https://account.xiaomi.com/identity/list")
                .map_err(|_| PassportLoginError::ServiceUnavailable)?;
            {
                let mut qp = list_url.query_pairs_mut();
                qp.append_pair("sid", "miconnect");
                if !self.context.is_empty() {
                    qp.append_pair("context", &self.context);
                }
                qp.append_pair("_locale", "zh_CN");
            }
            let (l_status, l_body) = self.send_request(&client, false, list_url, None).await?;
            let list_json = Self::parse_passport_json(l_status, &l_body)?;
            if let Some(ctx) = list_json.get("context").and_then(Value::as_str) {
                self.context = ctx.to_owned();
            }
            let mut has_sms = false;
            let mut has_email = false;
            if let Some(opts) = list_json.get("options").and_then(Value::as_array) {
                for opt in opts {
                    let s = opt
                        .as_i64()
                        .map(|n| n.to_string())
                        .or_else(|| opt.as_str().map(str::to_owned))
                        .unwrap_or_default();
                    if s == "4" {
                        has_sms = true;
                    } else if s == "8" {
                        has_email = true;
                    }
                }
            }
            let ch = if has_sms {
                VerifyChannel::Sms
            } else if has_email {
                VerifyChannel::Email
            } else {
                return Err(PassportLoginError::NoVerifyChannel);
            };
            self.channel = Some(ch);
            return self.send_code_with_client(&client).await;
        }

        self.complete_sts(&client, &json).await
    }

    async fn send_code_async(&mut self) -> Result<LoginStepOutcome, PassportLoginError> {
        let client = Self::build_client().await?;
        self.send_code_with_client(&client).await
    }

    async fn send_code_with_client(
        &mut self,
        client: &reqwest::Client,
    ) -> Result<LoginStepOutcome, PassportLoginError> {
        let ch = self.channel.unwrap_or(VerifyChannel::Sms);
        let init_endpoint = match ch {
            VerifyChannel::Sms => "verifyPhone",
            VerifyChannel::Email => "verifyEmail",
        };
        if let Ok(mut init_url) = reqwest::Url::parse(&format!(
            "https://account.xiaomi.com/identity/auth/{init_endpoint}"
        )) {
            {
                let mut qp = init_url.query_pairs_mut();
                qp.append_pair("_flag", ch.flag());
                qp.append_pair("_json", "true");
                if !self.context.is_empty() {
                    qp.append_pair("context", &self.context);
                }
            }
            let _ = self.send_request(client, false, init_url, None).await;
        }

        let endpoint = match ch {
            VerifyChannel::Sms => "sendPhoneTicket",
            VerifyChannel::Email => "sendEmailTicket",
        };
        let mut url =
            reqwest::Url::parse(&format!("https://account.xiaomi.com/identity/auth/{endpoint}"))
                .map_err(|_| PassportLoginError::ServiceUnavailable)?;
        let dc = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis().to_string())
            .unwrap_or_default();
        {
            let mut qp = url.query_pairs_mut();
            qp.append_pair("_dc", &dc);
            qp.append_pair("sid", "miconnect");
            if !self.context.is_empty() {
                qp.append_pair("context", &self.context);
            }
            qp.append_pair("mask", "0");
            qp.append_pair("_locale", "zh_CN");
        }
        let mut form = vec![
            ("_json".to_owned(), "true".to_owned()),
            ("retry".to_owned(), "0".to_owned()),
            ("icode".to_owned(), String::new()),
        ];
        if let Some(ick) = self.cookies.get("ick").cloned() {
            form.push(("ick".to_owned(), ick));
        }
        let (status, body) = self.send_request(client, true, url, Some(form)).await?;
        let json = Self::parse_passport_json(status, &body)?;
        classify_send_code_response(&json)
    }

    async fn verify_code_async(
        &mut self,
        ticket: &str,
    ) -> Result<LoginStepOutcome, PassportLoginError> {
        let ch = self.channel.unwrap_or(VerifyChannel::Sms);
        let endpoint = match ch {
            VerifyChannel::Sms => "verifyPhone",
            VerifyChannel::Email => "verifyEmail",
        };
        let client = Self::build_client().await?;
        let mut url =
            reqwest::Url::parse(&format!("https://account.xiaomi.com/identity/auth/{endpoint}"))
                .map_err(|_| PassportLoginError::ServiceUnavailable)?;
        let dc = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis().to_string())
            .unwrap_or_default();
        {
            let mut qp = url.query_pairs_mut();
            qp.append_pair("_dc", &dc);
            qp.append_pair("sid", "miconnect");
            if !self.context.is_empty() {
                qp.append_pair("context", &self.context);
            }
            qp.append_pair("mask", "0");
            qp.append_pair("_locale", "zh_CN");
            qp.append_pair("_flag", ch.flag());
        }
        let mut form = vec![
            ("_flag".to_owned(), ch.flag().to_owned()),
            ("ticket".to_owned(), ticket.trim().to_owned()),
            ("trust".to_owned(), "true".to_owned()),
            ("_json".to_owned(), "true".to_owned()),
        ];
        if let Some(ick) = self.cookies.get("ick").cloned() {
            form.push(("ick".to_owned(), ick));
        }
        let (status, body) = self.send_request(&client, true, url, Some(form)).await?;
        let json = Self::parse_passport_json(status, &body)?;
        check_verify_code_response(&json)?;
        if let Some(loc) = json
            .get("location")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if let Ok(base) = reqwest::Url::parse("https://account.xiaomi.com") {
                if let Ok(loc_url) = base.join(loc) {
                    let _ = self.send_request(&client, false, loc_url.clone(), None).await;
                    for (k, v) in loc_url.query_pairs() {
                        if k == "confirmUrl" && !v.is_empty() {
                            if let Ok(confirm_url) = base.join(&v) {
                                let _ = self.send_request(&client, false, confirm_url, None).await;
                            }
                        }
                    }
                }
            }
        }
        self.cookies.remove("serviceToken");
        let mut login = self.password_login_exchange(&client).await?;
        if login
            .get("location")
            .and_then(Value::as_str)
            .unwrap_or("")
            .is_empty()
            && login.get("result").and_then(Value::as_str) == Some("ok")
        {
            let sl_url = reqwest::Url::parse(
                "https://account.xiaomi.com/pass/serviceLogin?sid=miconnect&_json=true",
            )
            .map_err(|_| PassportLoginError::ServiceUnavailable)?;
            let (s, b) = self.send_request(&client, false, sl_url, None).await?;
            login = Self::parse_passport_json(s, &b)?;
        }
        self.complete_sts(&client, &login).await
    }

    async fn complete_sts(
        &mut self,
        client: &reqwest::Client,
        json: &Value,
    ) -> Result<LoginStepOutcome, PassportLoginError> {
        let ssecurity = json
            .get("ssecurity")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let nonce = json
            .get("nonce")
            .and_then(|v| v.as_i64().map(|n| n.to_string()).or_else(|| v.as_str().map(str::to_owned)))
            .unwrap_or_default();
        let location = json
            .get("location")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let user_id = json
            .get("userId")
            .and_then(|v| v.as_i64().map(|n| n.to_string()).or_else(|| v.as_str().map(str::to_owned)))
            .or_else(|| self.cookies.get("userId").cloned())
            .unwrap_or_default();

        if json_code_string(json).as_deref().is_some_and(|c| c != "0")
            || ssecurity.is_empty()
            || nonce.is_empty()
            || location.is_empty()
            || user_id.is_empty()
        {
            return Err(classify_service_login_failure(json));
        }

        let mut sts_url = reqwest::Url::parse(&location).map_err(|_| {
            tracing::warn!("解析小米账号 STS 授权地址失败");
            PassportLoginError::StsFailed
        })?;
        let sign = client_sign(&nonce, &ssecurity);
        {
            let mut qp = sts_url.query_pairs_mut();
            qp.append_pair("clientSign", &sign);
            qp.append_pair("_userIdNeedEncrypt", "true");
        }
        self.cookies.remove("serviceToken");
        let (status, _) = self.send_request(client, false, sts_url, None).await?;
        let service_token = self.cookies.get("serviceToken").cloned().unwrap_or_default();
        let c_user_id = self
            .cookies
            .get("cUserId")
            .cloned()
            .or_else(|| json.get("cUserId").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_default();
        let pass_token = json
            .get("passToken")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| self.cookies.get("passToken").cloned())
            .unwrap_or_default();

        if !(200..300).contains(&status) || service_token.is_empty() || c_user_id.is_empty() {
            tracing::warn!(
                status,
                has_service_token = !service_token.is_empty(),
                has_c_user_id = !c_user_id.is_empty(),
                "未能完成小米账号 STS 令牌签发"
            );
            return Err(PassportLoginError::StsFailed);
        }

        self.cookies.clear();
        self.password_hash.clear();
        Ok(LoginStepOutcome::Authenticated(XiaomiLoginCredential {
            user_id,
            service_token,
            c_user_id,
            ssecurity,
            pass_token,
        }))
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct CloudSidToken {
    pub sid: String,
    pub user_id: String,
    pub c_user_id: String,
    pub service_token: String,
    pub ssecurity: String,
    pub expires_at_ms: u64,
}

fn clear_cloud_sid_cache(map: &mut BTreeMap<(PathBuf, String, String), CloudSidToken>) {
    map.clear();
}

static CLOUD_SID_CACHE: crate::host::lock_policy::CacheMutex<
    BTreeMap<(PathBuf, String, String), CloudSidToken>,
> = crate::host::lock_policy::CacheMutex::with_repair(
    BTreeMap::new(),
    "小米云 SID 令牌缓存",
    clear_cloud_sid_cache,
);

fn cloud_tokens_cache_path(data_dir: &Path, user_id: &str) -> PathBuf {
    data_dir
        .join("xiaomi")
        .join(format!("cloud_tokens_{user_id}.json"))
}

use crate::host::clock::unix_ms as now_ms;

/// 判断域名是否属于受信任的小米 STS 授权域名（精确匹配或子域名）。
pub(super) fn is_trusted_xiaomi_sts_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    ["xiaomi.com", "xiaomi.net", "mi.com", "miui.com"]
        .iter()
        .any(|domain| h == *domain || h.ends_with(&format!(".{domain}")))
}

/// 将设备标识规范化为 `pc_<alnum_dash_underscore>`，避免重复 `pc_` 前缀并在为空时回退默认值。
pub(super) fn normalize_passport_device_id(device_id: &str) -> String {
    let sanitized: String = device_id
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    let mut rest = sanitized.as_str();
    while rest.len() >= 3 && rest[..3].eq_ignore_ascii_case("pc_") {
        rest = &rest[3..];
    }
    if rest.is_empty() {
        "pc_desktop".to_owned()
    } else {
        format!("pc_{rest}")
    }
}

/// 计算 Passport `uDevId` Cookie：`BASE64(SHA1(format!("{user_id}{normalized_device_id}")))`。
pub(super) fn compute_u_dev_id(user_id: &str, normalized_device_id: &str) -> String {
    let digest = Sha1::digest(format!("{user_id}{normalized_device_id}").as_bytes());
    base64::engine::general_purpose::STANDARD.encode(digest)
}

#[cfg(test)]
pub(crate) fn insert_test_cloud_sid_token(data_dir: &Path, token: CloudSidToken) {
    let key = (data_dir.to_path_buf(), token.user_id.clone(), token.sid.clone());
    CLOUD_SID_CACHE.lock().insert(key, token);
}

pub fn clear_cached_cloud_tokens(data_dir: &Path, user_id: &str) {
    CLOUD_SID_CACHE
        .lock()
        .retain(|(dir, uid, _), _| dir != data_dir || uid != user_id);
    let _ = fs::remove_file(cloud_tokens_cache_path(data_dir, user_id));
}

pub fn invalidate_cached_cloud_sid(data_dir: &Path, user_id: &str, sid: &str) {
    CLOUD_SID_CACHE
        .lock()
        .remove(&(data_dir.to_path_buf(), user_id.to_string(), sid.to_string()));
}

fn load_disk_cached_cloud_sid(data_dir: &Path, user_id: &str, sid: &str) -> Option<CloudSidToken> {
    let raw = fs::read_to_string(cloud_tokens_cache_path(data_dir, user_id)).ok()?;
    let map: BTreeMap<String, CloudSidToken> = serde_json::from_str(&raw).ok()?;
    let tok = map.get(sid)?.clone();
    if tok.expires_at_ms > now_ms() && !tok.service_token.is_empty() {
        Some(tok)
    } else {
        None
    }
}

fn save_disk_cached_cloud_sid(data_dir: &Path, token: &CloudSidToken) {
    let path = cloud_tokens_cache_path(data_dir, &token.user_id);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut map: BTreeMap<String, CloudSidToken> = fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    map.insert(token.sid.clone(), token.clone());
    if let Ok(text) = serde_json::to_string(&map) {
        let _ = crate::host::atomic_file::write(&path, text.as_bytes());
    }
}

/// 单次账号会话的缓存写入门禁；宿主实现账号切换与写入的串行化。
pub(crate) type CacheWriteGate = std::sync::Arc<dyn Fn(&mut dyn FnMut()) -> bool + Send + Sync>;

fn guarded_cache_write(gate: Option<&CacheWriteGate>, write: impl FnOnce()) -> anyhow::Result<()> {
    if let Some(gate) = gate {
        let mut write = Some(write);
        anyhow::ensure!(gate(&mut || { if let Some(write) = write.take() { write(); } }), "小米云账号会话已变化");
    } else { write(); }
    Ok(())
}

pub async fn exchange_pass_token_for_sid_async(
    data_dir: &Path,
    user_id: &str,
    pass_token: &str,
    initial_c_user_id: &str,
    sid: &str,
    force_refresh: bool,
    cache_gate: Option<&CacheWriteGate>,
) -> anyhow::Result<CloudSidToken> {
    guarded_cache_write(cache_gate, || {})?;
    if user_id.trim().is_empty() || pass_token.trim().is_empty() {
        bail!("当前登录态缺少 passToken，请重新登录小米账号以启用云服务");
    }
    let key = (data_dir.to_path_buf(), user_id.to_string(), sid.to_string());
    if !force_refresh {
        {
            let guard = CLOUD_SID_CACHE.lock();
            if let Some(cached) = guard.get(&key) {
                if cached.expires_at_ms > now_ms() {
                    return Ok(cached.clone());
                }
            }
        }
        if let Some(disk_tok) = load_disk_cached_cloud_sid(data_dir, user_id, sid) {
            let write = || {
                CLOUD_SID_CACHE.lock().insert(key, disk_tok.clone());
            };
            guarded_cache_write(cache_gate, write)?;
            return Ok(disk_tok);
        }
    }

    let client = crate::host::tls::client_builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20))
        .build()
        .context("创建小米云鉴权客户端失败")?;

    let raw_device_id = crate::host::config::AppConfig::load_readonly(data_dir).device_id;
    let norm_device_id = normalize_passport_device_id(&raw_device_id);
    let u_dev_id = compute_u_dev_id(user_id.trim(), &norm_device_id);

    let mut cookie_parts = vec![
        format!("passToken={}", pass_token.trim()),
        format!("userId={}", user_id.trim()),
        format!("deviceId={norm_device_id}"),
        format!("uDevId={u_dev_id}"),
        "uLocale=zh_CN".to_owned(),
        "pass_ua=pc".to_owned(),
    ];
    if !initial_c_user_id.trim().is_empty() {
        cookie_parts.push(format!("cUserId={}", initial_c_user_id.trim()));
    }

    let resp = client
        .get("https://account.xiaomi.com/pass/serviceLogin")
        .query(&[
            ("_locale", "zh_CN"),
            ("_snsNone", "true"),
            ("sid", sid),
            ("_json", "true"),
        ])
        .header(COOKIE, cookie_parts.join("; "))
        .header(USER_AGENT, PASSPORT_UA)
        .send()
        .await
        .with_context(|| format!("请求小米云 {sid} serviceLogin 失败"))?;

    let status = resp.status();
    let mut cookies = BTreeMap::<String, String>::new();
    if !initial_c_user_id.trim().is_empty() {
        cookies.insert("cUserId".to_owned(), initial_c_user_id.trim().to_owned());
    }
    absorb_set_cookies(resp.headers(), &mut cookies);
    let pragma = resp
        .headers()
        .get("extension-pragma")
        .or_else(|| resp.headers().get("Extension-Pragma"))
        .and_then(|v| v.to_str().ok())
        .and_then(|s| serde_json::from_str::<Value>(s).ok());
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!("小米云 {sid} serviceLogin 返回 HTTP {}", status.as_u16());
    }
    let trimmed = body.trim().strip_prefix("&&&START&&&").unwrap_or(body.trim());
    let json: Value = serde_json::from_str(trimmed)
        .with_context(|| format!("解析小米云 {sid} serviceLogin 响应失败"))?;
    let code = json.get("code").and_then(Value::as_i64).unwrap_or(-1);
    if code != 0 {
        let desc = json
            .get("description")
            .or_else(|| json.get("desc"))
            .and_then(Value::as_str)
            .unwrap_or("凭证已失效");
        bail!("小米云 {sid} 鉴权失败 ({desc}, code={code})");
    }
    let location = json
        .get("location")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let ssecurity = json
        .get("ssecurity")
        .and_then(Value::as_str)
        .or_else(|| pragma.as_ref().and_then(|p| p.get("ssecurity")).and_then(Value::as_str))
        .unwrap_or("")
        .trim()
        .to_owned();
    let nonce = json
        .get("nonce")
        .and_then(|v| v.as_i64().map(|n| n.to_string()).or_else(|| v.as_str().map(str::to_owned)))
        .or_else(|| {
            pragma.as_ref().and_then(|p| p.get("nonce")).and_then(|v| {
                v.as_i64()
                    .map(|n| n.to_string())
                    .or_else(|| v.as_str().map(str::to_owned))
            })
        })
        .unwrap_or_default();

    if location.is_empty() || ssecurity.is_empty() || nonce.is_empty() {
        bail!("小米云 {sid} 令牌签发响应不完整 (缺少 location/ssecurity/nonce)");
    }

    let mut sts_url = reqwest::Url::parse(&location).context("解析小米云 STS 跳转地址失败")?;
    let sign = client_sign(&nonce, &ssecurity);
    sts_url
        .query_pairs_mut()
        .append_pair("clientSign", &sign)
        .append_pair("_userIdNeedEncrypt", "true");

    for hop in 0..=5 {
        let host = sts_url.host_str().unwrap_or("");
        if sts_url.scheme() != "https" || !is_trusted_xiaomi_sts_host(host) {
            bail!("拒绝访问不受信任的 STS 域名: {host}");
        }
        let cookie_hdr = format_cookie_header(&cookies);
        let mut req = client.get(sts_url.clone()).header(USER_AGENT, PASSPORT_UA);
        if !cookie_hdr.is_empty() {
            req = req.header(COOKIE, cookie_hdr);
        }
        let sts_resp = req.send().await.context("请求小米云 STS 令牌失败")?;
        absorb_set_cookies(sts_resp.headers(), &mut cookies);
        let sts_status = sts_resp.status();
        if sts_status.is_redirection() {
            if hop == 5 {
                bail!("小米云 STS 跳转次数过多");
            }
            let next_loc = sts_resp
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .context("STS 重定向缺少 Location 头")?;
            sts_url = sts_url.join(next_loc).context("解析 STS 重定向地址失败")?;
            continue;
        }
        if !sts_status.is_success() {
            bail!("小米云 STS 返回 HTTP {}", sts_status.as_u16());
        }
        break;
    }

    let sid_cookie_key = format!("{sid}_serviceToken");
    let service_token = cookies
        .get(&sid_cookie_key)
        .or_else(|| cookies.get("serviceToken"))
        .cloned()
        .unwrap_or_default();
    if service_token.is_empty() {
        bail!("小米云 {sid} STS 未返回 serviceToken Cookie");
    }
    let c_user_id = cookies
        .get("cUserId")
        .cloned()
        .or_else(|| json.get("cUserId").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| initial_c_user_id.to_owned());

    let token = CloudSidToken {
        sid: sid.to_owned(),
        user_id: user_id.to_owned(),
        c_user_id,
        service_token,
        ssecurity,
        expires_at_ms: now_ms() + 6 * 3600 * 1000,
    };
    let write = || {
        CLOUD_SID_CACHE.lock().insert(key, token.clone());
        save_disk_cached_cloud_sid(data_dir, &token);
    };
    guarded_cache_write(cache_gate, write)?;
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn service_login_failure_distinguishes_invalid_credentials_captcha_and_rate_limit() {
        assert_eq!(
            classify_service_login_failure(&json!({
                "code": 70016,
                "result": "error",
                "desc": "登录验证失败",
                "captchaUrl": null
            })),
            PassportLoginError::InvalidCredentials
        );
        assert_eq!(
            classify_service_login_failure(&json!({
                "code": 70016,
                "captchaUrl": "/pass/getCode?icodeType=login"
            })),
            PassportLoginError::InvalidCredentials
        );
        assert_eq!(
            classify_service_login_failure(&json!({ "code": 20003, "result": "error" })),
            PassportLoginError::InvalidCredentials
        );
        assert_eq!(
            classify_service_login_failure(&json!({ "code": 70002 })),
            PassportLoginError::InvalidCredentials
        );
        assert_eq!(
            classify_service_login_failure(&json!({
                "code": 87001,
                "captchaUrl": "/pass/getCode?icodeType=login"
            })),
            PassportLoginError::CaptchaRequired
        );
        assert_eq!(
            classify_service_login_failure(&json!({
                "code": 0,
                "captchaUrl": "/pass/getCode?icodeType=login"
            })),
            PassportLoginError::CaptchaRequired
        );
        assert_eq!(
            classify_service_login_failure(&json!({ "code": 70022 })),
            PassportLoginError::RateLimited
        );
        assert_eq!(
            classify_service_login_failure(&json!({ "code": "20024" })),
            PassportLoginError::RateLimited
        );
        assert_eq!(
            classify_service_login_failure(&json!({})),
            PassportLoginError::InvalidCredentials
        );
    }

    #[test]
    fn send_and_verify_code_responses_map_to_typed_outcomes() {
        let sent = classify_send_code_response(&json!({ "code": 0, "data": { "wt": 45 } }))
            .expect("send code ok");
        assert!(matches!(
            sent,
            LoginStepOutcome::CodeSent {
                cooldown_secs: 45,
                rate_limited: false
            }
        ));

        let limited = classify_send_code_response(&json!({ "code": 70022, "data": { "wt": 12 } }))
            .expect("rate limited send code");
        assert!(matches!(
            limited,
            LoginStepOutcome::CodeSent {
                cooldown_secs: 12,
                rate_limited: true
            }
        ));

        assert_eq!(
            classify_send_code_response(&json!({ "code": 70001, "desc": "internal" })).unwrap_err(),
            PassportLoginError::SendCodeFailed
        );

        assert_eq!(check_verify_code_response(&json!({ "code": 0 })), Ok(()));
        assert_eq!(
            check_verify_code_response(&json!({ "code": 70022 })),
            Err(PassportLoginError::RateLimited)
        );
        assert_eq!(
            check_verify_code_response(&json!({ "code": 70016 })),
            Err(PassportLoginError::InvalidVerificationCode)
        );
        assert_eq!(
            check_verify_code_response(&json!({ "code": 87001 })),
            Err(PassportLoginError::InvalidVerificationCode)
        );
    }

    #[test]
    fn parse_passport_json_strips_prefix_and_maps_http_and_syntax_errors() {
        let parsed = PassportLoginSession::parse_passport_json(
            200,
            r#"&&&START&&&{"code":70016,"desc":"登录验证失败"}"#,
        )
        .expect("parse passport json");
        assert_eq!(json_code_string(&parsed).as_deref(), Some("70016"));
        assert_eq!(
            PassportLoginSession::parse_passport_json(503, "Service Unavailable").unwrap_err(),
            PassportLoginError::ServiceUnavailable
        );
        assert_eq!(
            PassportLoginSession::parse_passport_json(200, "not-json").unwrap_err(),
            PassportLoginError::ServiceUnavailable
        );
    }
}
