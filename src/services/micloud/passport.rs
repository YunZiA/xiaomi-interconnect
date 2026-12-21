use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use reqwest::header::{COOKIE, HeaderMap, LOCATION, SET_COOKIE, USER_AGENT};
use serde_json::{Value, json};

use crate::continuity::identity::account::client_sign;

fn saved_login_json_path() -> PathBuf {
    crate::paths::default_data_directory()
        .join("xiaomi")
        .join("saved_login.json")
}

pub fn load_saved_login_credentials() -> (String, String, bool) {
    let path = saved_login_json_path();
    let Ok(raw) = fs::read_to_string(&path) else {
        return (String::new(), String::new(), true);
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return (String::new(), String::new(), true);
    };
    let account = val
        .get("account")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let remember = val.get("remember").and_then(Value::as_bool).unwrap_or(true);
    let password = if remember {
        val.get("password")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    } else {
        String::new()
    };
    (account, password, remember)
}

pub fn save_login_credentials(account: &str, password: &str, remember: bool) {
    let path = saved_login_json_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let payload = json!({
        "account": account,
        "password": if remember { password } else { "" },
        "remember": remember,
    });
    if let Ok(text) = serde_json::to_string(&payload) {
        let _ = fs::write(&path, text);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }
    }
}

/// Pure Rust RFC 1321 MD5 implementation for Xiaomi Passport `serviceLoginAuth2` password hashing.
fn md5_hex_upper(input: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20,
        5, 9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
        6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            let b = &chunk[i * 4..i * 4 + 4];
            *word = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | (!b & d), i),
                16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            b = b.wrapping_add(
                a.wrapping_add(f)
                    .wrapping_add(K[i])
                    .wrapping_add(m[g])
                    .rotate_left(S[i]),
            );
            a = temp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut digest = [0u8; 16];
    digest[0..4].copy_from_slice(&a0.to_le_bytes());
    digest[4..8].copy_from_slice(&b0.to_le_bytes());
    digest[8..12].copy_from_slice(&c0.to_le_bytes());
    digest[12..16].copy_from_slice(&d0.to_le_bytes());
    hex::encode_upper(digest)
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
                self.cookies.remove(k);
            } else {
                self.cookies.insert(k.to_owned(), v.to_owned());
            }
        }
    }

    fn cookie_header(&self) -> String {
        self.cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    }

    async fn send_request(
        &mut self,
        client: &reqwest::Client,
        mut is_post: bool,
        mut url: reqwest::Url,
        mut form: Option<Vec<(String, String)>>,
    ) -> anyhow::Result<(u16, String)> {
        for _ in 0..=5 {
            let host = url.host_str().unwrap_or("");
            if url.scheme() != "https"
                || (host != "account.xiaomi.com" && host != "sts-idm.api.io.mi.com")
            {
                bail!("账号服务返回了不受信任的验证地址");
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
            let resp = req.send().await.context("连接小米账号服务失败")?;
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
                    url = url.join(&loc_str).context("解析跳转地址失败")?;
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
        bail!("账号验证跳转次数过多，请重试")
    }

    fn parse_passport_json(status: u16, body: &str) -> anyhow::Result<Value> {
        if !(200..300).contains(&status) {
            bail!("账号服务暂不可用 (HTTP {status})");
        }
        let trimmed = body.trim().strip_prefix("&&&START&&&").unwrap_or(body.trim());
        serde_json::from_str(trimmed).context("解析小米账号响应数据失败")
    }

    pub fn login_blocking(
        &mut self,
        account: &str,
        password: &str,
    ) -> anyhow::Result<LoginStepOutcome> {
        crate::runtime::async_rt::block_on_borrowed(self.login_async(account, password))
    }

    pub fn send_code_blocking(&mut self) -> anyhow::Result<LoginStepOutcome> {
        crate::runtime::async_rt::block_on_borrowed(self.send_code_async())
    }

    pub fn verify_code_blocking(&mut self, code: &str) -> anyhow::Result<LoginStepOutcome> {
        crate::runtime::async_rt::block_on_borrowed(self.verify_code_async(code))
    }

    async fn build_client() -> anyhow::Result<reqwest::Client> {
        crate::tls::client_builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20))
            .build()
            .context("创建 HTTP 客户端失败")
    }

    async fn password_login_exchange(&mut self, client: &reqwest::Client) -> anyhow::Result<Value> {
        let url = reqwest::Url::parse("https://account.xiaomi.com/pass/serviceLoginAuth2")?;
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
    ) -> anyhow::Result<LoginStepOutcome> {
        self.cookies.clear();
        self.context.clear();
        self.account = account.trim().to_owned();
        self.password_hash = md5_hex_upper(password.as_bytes());

        let client = Self::build_client().await?;
        let json = self.password_login_exchange(&client).await?;

        if let Some(notify) = json
            .get("notificationUrl")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && *s != "null")
        {
            let notify_url = reqwest::Url::parse(notify).context("解析安全验证地址失败")?;
            for (k, v) in notify_url.query_pairs() {
                if k == "context" {
                    self.context = v.into_owned();
                }
            }
            let (status, _) = self.send_request(&client, false, notify_url, None).await?;
            if !(200..300).contains(&status) {
                bail!("无法启动安全验证，请重试");
            }
            let mut list_url = reqwest::Url::parse("https://account.xiaomi.com/identity/list")?;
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
                bail!("该账号未开启可用的短信或邮箱二次验证");
            };
            self.channel = Some(ch);
            return self.send_code_with_client(&client).await;
        }

        self.complete_sts(&client, &json).await
    }

    async fn send_code_async(&mut self) -> anyhow::Result<LoginStepOutcome> {
        let client = Self::build_client().await?;
        self.send_code_with_client(&client).await
    }

    async fn send_code_with_client(
        &mut self,
        client: &reqwest::Client,
    ) -> anyhow::Result<LoginStepOutcome> {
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
            reqwest::Url::parse(&format!("https://account.xiaomi.com/identity/auth/{endpoint}"))?;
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
        let code = json
            .get("code")
            .and_then(|v| v.as_i64().map(|n| n.to_string()).or_else(|| v.as_str().map(str::to_owned)))
            .unwrap_or_default();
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
            let desc = json
                .get("description")
                .or_else(|| json.get("desc"))
                .or_else(|| json.get("reason"))
                .and_then(Value::as_str)
                .unwrap_or("请稍后重试");
            bail!("验证码发送失败 ({desc}, code {code})")
        }
    }

    async fn verify_code_async(&mut self, ticket: &str) -> anyhow::Result<LoginStepOutcome> {
        let ch = self.channel.unwrap_or(VerifyChannel::Sms);
        let endpoint = match ch {
            VerifyChannel::Sms => "verifyPhone",
            VerifyChannel::Email => "verifyEmail",
        };
        let client = Self::build_client().await?;
        let mut url =
            reqwest::Url::parse(&format!("https://account.xiaomi.com/identity/auth/{endpoint}"))?;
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
        let code = json
            .get("code")
            .and_then(|v| v.as_i64().map(|n| n.to_string()).or_else(|| v.as_str().map(str::to_owned)))
            .unwrap_or_default();
        if code != "0" {
            let desc = json
                .get("description")
                .or_else(|| json.get("desc"))
                .or_else(|| json.get("reason"))
                .and_then(Value::as_str)
                .unwrap_or("验证码错误或已过期");
            bail!("{desc} (code {code})，请核对后重试");
        }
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
            )?;
            let (s, b) = self.send_request(&client, false, sl_url, None).await?;
            login = Self::parse_passport_json(s, &b)?;
        }
        self.complete_sts(&client, &login).await
    }

    async fn complete_sts(
        &mut self,
        client: &reqwest::Client,
        json: &Value,
    ) -> anyhow::Result<LoginStepOutcome> {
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

        if ssecurity.is_empty() || nonce.is_empty() || location.is_empty() || user_id.is_empty() {
            bail!("账号或密码不正确，请检查后重试");
        }

        let mut sts_url = reqwest::Url::parse(&location).context("解析 STS 授权地址失败")?;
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
            bail!("未能完成小米账号 STS 令牌签发");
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

static CLOUD_SID_CACHE: std::sync::Mutex<BTreeMap<(String, String), CloudSidToken>> =
    std::sync::Mutex::new(BTreeMap::new());

fn cloud_tokens_cache_path(user_id: &str) -> PathBuf {
    crate::paths::default_data_directory()
        .join("xiaomi")
        .join(format!("cloud_tokens_{user_id}.json"))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn is_trusted_xiaomi_sts_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    ["xiaomi.com", "xiaomi.net", "mi.com", "miui.com"]
        .iter()
        .any(|domain| h == *domain || h.ends_with(&format!(".{domain}")))
}

pub fn clear_cached_cloud_tokens(user_id: &str) {
    if let Ok(mut guard) = CLOUD_SID_CACHE.lock() {
        guard.retain(|(uid, _), _| uid != user_id);
    }
    let _ = fs::remove_file(cloud_tokens_cache_path(user_id));
}

pub fn invalidate_cached_cloud_sid(user_id: &str, sid: &str) {
    if let Ok(mut guard) = CLOUD_SID_CACHE.lock() {
        guard.remove(&(user_id.to_owned(), sid.to_owned()));
    }
}

fn load_disk_cached_cloud_sid(user_id: &str, sid: &str) -> Option<CloudSidToken> {
    let raw = fs::read_to_string(cloud_tokens_cache_path(user_id)).ok()?;
    let map: BTreeMap<String, CloudSidToken> = serde_json::from_str(&raw).ok()?;
    let tok = map.get(sid)?.clone();
    if tok.expires_at_ms > now_ms() && !tok.service_token.is_empty() {
        Some(tok)
    } else {
        None
    }
}

fn save_disk_cached_cloud_sid(token: &CloudSidToken) {
    let path = cloud_tokens_cache_path(&token.user_id);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut map: BTreeMap<String, CloudSidToken> = fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    map.insert(token.sid.clone(), token.clone());
    if let Ok(text) = serde_json::to_string(&map) {
        let _ = fs::write(&path, text);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }
    }
}

pub async fn exchange_pass_token_for_sid_async(
    user_id: &str,
    pass_token: &str,
    initial_c_user_id: &str,
    sid: &str,
    force_refresh: bool,
) -> anyhow::Result<CloudSidToken> {
    if user_id.trim().is_empty() || pass_token.trim().is_empty() {
        bail!("当前登录态缺少 passToken，请重新登录小米账号以启用云服务");
    }
    let key = (user_id.to_owned(), sid.to_owned());
    if !force_refresh {
        if let Ok(guard) = CLOUD_SID_CACHE.lock() {
            if let Some(cached) = guard.get(&key) {
                if cached.expires_at_ms > now_ms() {
                    return Ok(cached.clone());
                }
            }
        }
        if let Some(disk_tok) = load_disk_cached_cloud_sid(user_id, sid) {
            if let Ok(mut guard) = CLOUD_SID_CACHE.lock() {
                guard.insert(key, disk_tok.clone());
            }
            return Ok(disk_tok);
        }
    }

    let client = crate::tls::client_builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20))
        .build()
        .context("创建小米云鉴权客户端失败")?;

    let mut cookie_parts = vec![
        format!("passToken={}", pass_token.trim()),
        format!("userId={}", user_id.trim()),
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
    let absorb_headers = |headers: &HeaderMap, jar: &mut BTreeMap<String, String>| {
        for val in headers.get_all(SET_COOKIE) {
            let Ok(raw) = val.to_str() else { continue };
            let pair = raw.split(';').next().unwrap_or("").trim();
            let Some((k, v)) = pair.split_once('=') else { continue };
            let k = k.trim();
            let v = v.trim();
            if !k.is_empty() && !v.is_empty() && v != "EXPIRED" {
                jar.insert(k.to_owned(), v.to_owned());
            }
        }
    };
    absorb_headers(resp.headers(), &mut cookies);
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
        let cookie_hdr = cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ");
        let mut req = client.get(sts_url.clone()).header(USER_AGENT, PASSPORT_UA);
        if !cookie_hdr.is_empty() {
            req = req.header(COOKIE, cookie_hdr);
        }
        let sts_resp = req.send().await.context("请求小米云 STS 令牌失败")?;
        absorb_headers(sts_resp.headers(), &mut cookies);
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
    if let Ok(mut guard) = CLOUD_SID_CACHE.lock() {
        guard.insert(key, token.clone());
    }
    save_disk_cached_cloud_sid(&token);
    Ok(token)
}
