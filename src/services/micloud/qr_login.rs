//! 小米 Passport 扫码登录协议实现。
//!
//! 负责二维码会话创建、受信任域名与图片字节校验、可取消的短/长轮询状态机，
//! 以及扫码确认后的 `miconnect` STS 授权令牌换取流程。

use std::collections::BTreeMap;
use std::future::Future;
use std::io::Cursor;
use std::time::{Duration, Instant};

use base64::Engine;
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE, COOKIE, HeaderMap, LOCATION, USER_AGENT};
use serde_json::Value;
use sha1::{Digest, Sha1};
use tokio::sync::watch;

use crate::continuity::identity::account::client_sign;

use super::passport::{
    PassportLoginError, XiaomiLoginCredential, absorb_set_cookies, format_cookie_header,
    has_non_empty_url, is_trusted_xiaomi_sts_host, json_code_string, parse_passport_json,
};

const PASSPORT_ORIGIN: &str = "https://account.xiaomi.com";
const QR_LOGIN_URL_ENDPOINT: &str = "https://account.xiaomi.com/longPolling/loginUrl";
const SERVICE_LOGIN_ENDPOINT: &str = "https://account.xiaomi.com/pass/serviceLogin";
const PRIMARY_SID: &str = "miconnect";
const FALLBACK_SID: &str = "miclaw";

/// 返回与当前桌面平台对齐的 `miNative` 风格 User-Agent，不携带任何真实设备或主机标识。
const fn qr_user_agent() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "miNative PC/4.0.5 SDKV/1.0.0 (macOS)"
    }
    #[cfg(target_os = "windows")]
    {
        "miNative PC/4.0.5 SDKV/1.0.0 (Windows)"
    }
    #[cfg(target_os = "linux")]
    {
        "miNative PC/4.0.5 SDKV/1.0.0 (Linux)"
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        "miNative PC/4.0.5 SDKV/1.0.0"
    }
}

const MAX_QR_IMAGE_BYTES: usize = 512 * 1024;
const DEFAULT_QR_TIMEOUT_SECS: u64 = 300;
const MIN_QR_TIMEOUT_SECS: u64 = 30;
const MAX_QR_TIMEOUT_SECS: u64 = 600;
const DEFAULT_SHORT_POLL_INTERVAL_SECS: u64 = 1;
const MIN_SHORT_POLL_INTERVAL_SECS: u64 = 1;
const MAX_SHORT_POLL_INTERVAL_SECS: u64 = 30;
const LONG_POLL_BACKOFF: Duration = Duration::from_secs(1);
const ERROR_RETRY_BACKOFF: Duration = Duration::from_secs(1);
const SHORT_POLL_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const LONG_POLL_REQUEST_TIMEOUT: Duration = Duration::from_secs(95);
const QR_CREATE_TIMEOUT: Duration = Duration::from_secs(15);
const QR_IMAGE_TIMEOUT: Duration = Duration::from_secs(5);
const STS_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_CONSECUTIVE_POLL_ERRORS: u8 = 4;
const MAX_STS_REDIRECT_HOPS: usize = 5;

/// 扫码登录二维码的图片编码格式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QrImageFormat {
    Png,
    Jpeg,
    Webp,
    Gif,
}

/// 扫码状态轮询模式，由 Passport 返回的 `sl` / `lp` / `loginUrl` 字段决定。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QrPollMode {
    /// 短轮询（`sl` 字段），按服务端返回的 `timeInterval` 周期请求。
    Short { interval: Duration },
    /// 长轮询（`lp` 或 `loginUrl` 字段），服务端保持连接直至状态变化或超时。
    Long,
}

/// 已创建的扫码登录会话，包含已校验的二维码图片字节与轮询上下文。
#[derive(Clone, Debug)]
pub struct QrSession {
    pub sid: String,
    pub qr_image_bytes: Vec<u8>,
    pub qr_image_format: QrImageFormat,
    pub poll_url: reqwest::Url,
    pub poll_mode: QrPollMode,
    pub expires_at: Instant,
    pub expires_in: Duration,
}

/// 扫码轮询流程的终态结果。
#[derive(Clone, Debug)]
pub enum QrPollOutcome {
    /// 手机端确认登录且完成 `miconnect` STS 换票。
    Authenticated(XiaomiLoginCredential),
    /// 二维码超过有效期或服务端返回 `410`。
    Expired,
    /// 本地主动取消或用户在手机端取消（服务端返回 `403`）。
    Cancelled,
}

/// 创建二维码会话：向小米 Passport 申请扫码链接并下载校验二维码图片。
///
/// 优先使用 `sid=miconnect`；仅当 HTTP 成功但 Passport 返回非 0 错误码或缺少二维码/轮询地址时，
/// 回退一次 `sid=miclaw`。网络或超时错误不触发回退。
pub async fn create_qr_session(device_id: &str) -> Result<QrSession, PassportLoginError> {
    let normalized_device_id = normalize_device_id(device_id);
    let client = build_qr_client()?;

    let meta = match request_qr_login_meta(&client, PRIMARY_SID, &normalized_device_id).await {
        Ok(meta) => meta,
        Err(QrCreateAttemptError::FallbackEligible) => {
            tracing::info!("扫码会话 miconnect 返回不可用，回退尝试 miclaw");
            match request_qr_login_meta(&client, FALLBACK_SID, &normalized_device_id).await {
                Ok(meta) => meta,
                Err(QrCreateAttemptError::Transport(err)) => return Err(err),
                Err(QrCreateAttemptError::FallbackEligible | QrCreateAttemptError::Fatal(_)) => {
                    return Err(PassportLoginError::QrCreateFailed);
                }
            }
        }
        Err(QrCreateAttemptError::Transport(err)) => return Err(err),
        Err(QrCreateAttemptError::Fatal(err)) => return Err(err),
    };

    let qr_image_bytes = download_qr_image(&client, &meta.qr_url).await?;
    let qr_image_format = validate_qr_image(&qr_image_bytes)?;
    let expires_at = Instant::now() + meta.expires_in;

    Ok(QrSession {
        sid: meta.sid,
        qr_image_bytes,
        qr_image_format,
        poll_url: meta.poll_url,
        poll_mode: meta.poll_mode,
        expires_at,
        expires_in: meta.expires_in,
    })
}

/// 持续轮询扫码登录状态，直至认证成功、二维码过期、被取消或连续错误达到阈值。
///
/// 每次网络请求与退避等待均受 `cancel_rx` 驱动的取消信号约束，触发后立即返回 `QrPollOutcome::Cancelled`。
pub async fn poll_qr_until_done(
    session: &QrSession,
    device_id: &str,
    cancel_rx: watch::Receiver<bool>,
) -> Result<QrPollOutcome, PassportLoginError> {
    let normalized_device_id = normalize_device_id(device_id);
    let client = build_qr_client()?;

    poll_qr_loop(
        session,
        cancel_rx,
        PollTiming::production(),
        |request_timeout| fetch_poll_once(&client, &session.poll_url, request_timeout),
        |scanned| complete_qr_sts(&client, &session.sid, &normalized_device_id, scanned),
    )
    .await
}

#[derive(Debug)]
struct QrLoginMeta {
    sid: String,
    qr_url: reqwest::Url,
    poll_url: reqwest::Url,
    poll_mode: QrPollMode,
    expires_in: Duration,
}

#[derive(Debug, PartialEq, Eq)]
enum QrCreateAttemptError {
    Transport(PassportLoginError),
    FallbackEligible,
    Fatal(PassportLoginError),
}

#[derive(Clone, Copy, Debug)]
struct PollTiming {
    long_backoff: Duration,
    error_backoff: Duration,
}

impl PollTiming {
    const fn production() -> Self {
        Self {
            long_backoff: LONG_POLL_BACKOFF,
            error_backoff: ERROR_RETRY_BACKOFF,
        }
    }
}

#[derive(Debug)]
enum PollFetchOutcome {
    Response {
        status: u16,
        headers: HeaderMap,
        body: String,
    },
    Timeout,
    NetworkError,
}

#[derive(Debug, Clone)]
struct ScannedAuthPayload {
    user_id: String,
    pass_token: String,
    c_user_id: String,
    location: Option<String>,
    ssecurity: Option<String>,
    nonce: Option<String>,
    cookies: BTreeMap<String, String>,
}

#[derive(Debug)]
enum PollHttpClassification {
    Cancelled,
    Expired,
    Pending,
    Authenticated(ScannedAuthPayload),
    ServiceError,
}

#[derive(Debug)]
struct Phase1StsMeta {
    location: reqwest::Url,
    ssecurity: String,
    nonce: String,
    c_user_id: Option<String>,
    pass_token: Option<String>,
}

fn build_qr_client() -> Result<reqwest::Client, PassportLoginError> {
    crate::tls::client_builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| {
            tracing::warn!("创建扫码登录 HTTP 客户端失败");
            PassportLoginError::NetworkUnavailable
        })
}

/// 将设备标识规范化为 `pc_<alnum_dash_underscore>`，避免重复 `pc_` 前缀并在为空时回退默认值。
fn normalize_device_id(device_id: &str) -> String {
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
fn compute_u_dev_id(user_id: &str, normalized_device_id: &str) -> String {
    let digest = Sha1::digest(format!("{user_id}{normalized_device_id}").as_bytes());
    base64::engine::general_purpose::STANDARD.encode(digest)
}

/// 精确提取 JSON 字符串或整型字段，保留 64 位正负整数完整精度。
fn json_exact_string(json: &Value, key: &str) -> Option<String> {
    match json.get(key)? {
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        _ => None,
    }
}

fn json_u64(json: &Value, key: &str) -> Option<u64> {
    match json.get(key)? {
        Value::Number(n) => n
            .as_u64()
            .or_else(|| n.as_i64().and_then(|v| u64::try_from(v).ok())),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn parse_extension_pragma(headers: &HeaderMap) -> Option<Value> {
    headers
        .get("extension-pragma")
        .or_else(|| headers.get("Extension-Pragma"))
        .and_then(|v| v.to_str().ok())
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
}

fn resolve_https_url(raw: &str) -> Option<reqwest::Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let base = reqwest::Url::parse(PASSPORT_ORIGIN).ok()?;
    let url = base.join(trimmed).ok()?;
    if url.scheme() != "https" {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let host = url.host_str()?;
    if host.is_empty() {
        return None;
    }
    Some(url)
}

fn is_trusted_qr_poll_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    h == "account.xiaomi.com" || h.ends_with(".account.xiaomi.com")
}

fn is_trusted_qr_image_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    ["xiaomi.com", "xiaomi.net", "mi-img.com", "mi.com"]
        .iter()
        .any(|domain| h == *domain || h.ends_with(&format!(".{domain}")))
}

fn parse_trusted_poll_url(raw: &str) -> Result<reqwest::Url, PassportLoginError> {
    let url = resolve_https_url(raw).ok_or(PassportLoginError::QrCreateFailed)?;
    let host = url.host_str().unwrap_or("");
    if !is_trusted_qr_poll_host(host) {
        tracing::warn!("拒绝不受信任的扫码轮询域名");
        return Err(PassportLoginError::QrCreateFailed);
    }
    Ok(url)
}

fn parse_trusted_qr_image_url(raw: &str) -> Result<reqwest::Url, PassportLoginError> {
    let url = resolve_https_url(raw).ok_or(PassportLoginError::QrCreateFailed)?;
    let host = url.host_str().unwrap_or("");
    if !is_trusted_qr_image_host(host) {
        tracing::warn!("拒绝不受信任的二维码图片域名");
        return Err(PassportLoginError::QrCreateFailed);
    }
    Ok(url)
}

fn parse_trusted_sts_url(raw: &str) -> Result<reqwest::Url, PassportLoginError> {
    let url = resolve_https_url(raw).ok_or(PassportLoginError::StsFailed)?;
    let host = url.host_str().unwrap_or("");
    if !is_trusted_xiaomi_sts_host(host) {
        tracing::warn!("拒绝不受信任的扫码 STS 授权域名");
        return Err(PassportLoginError::StsFailed);
    }
    Ok(url)
}

fn parse_qr_create_response(
    sid: &str,
    status: u16,
    body: &str,
) -> Result<QrLoginMeta, QrCreateAttemptError> {
    let json = parse_passport_json(status, body)
        .map_err(|_| QrCreateAttemptError::Fatal(PassportLoginError::QrCreateFailed))?;

    if json_code_string(&json).as_deref() != Some("0") {
        return Err(QrCreateAttemptError::FallbackEligible);
    }

    let Some(qr_raw) = json_exact_string(&json, "qr") else {
        return Err(QrCreateAttemptError::FallbackEligible);
    };

    let (poll_raw, poll_mode) = if let Some(sl) = json_exact_string(&json, "sl") {
        let interval_secs = json_u64(&json, "timeInterval")
            .filter(|&v| v > 0)
            .or_else(|| json_u64(&json, "slTimeInterval").filter(|&v| v > 0))
            .unwrap_or(DEFAULT_SHORT_POLL_INTERVAL_SECS)
            .clamp(MIN_SHORT_POLL_INTERVAL_SECS, MAX_SHORT_POLL_INTERVAL_SECS);
        (
            sl,
            QrPollMode::Short {
                interval: Duration::from_secs(interval_secs),
            },
        )
    } else if let Some(lp) = json_exact_string(&json, "lp") {
        (lp, QrPollMode::Long)
    } else if let Some(login_url) = json_exact_string(&json, "loginUrl") {
        (login_url, QrPollMode::Long)
    } else {
        return Err(QrCreateAttemptError::FallbackEligible);
    };

    let qr_url = parse_trusted_qr_image_url(&qr_raw).map_err(QrCreateAttemptError::Fatal)?;
    let poll_url = parse_trusted_poll_url(&poll_raw).map_err(QrCreateAttemptError::Fatal)?;

    let timeout_secs = json_u64(&json, "timeout")
        .filter(|&v| v > 0)
        .or_else(|| json_u64(&json, "slTimeout").filter(|&v| v > 0))
        .unwrap_or(DEFAULT_QR_TIMEOUT_SECS)
        .clamp(MIN_QR_TIMEOUT_SECS, MAX_QR_TIMEOUT_SECS);

    Ok(QrLoginMeta {
        sid: sid.to_owned(),
        qr_url,
        poll_url,
        poll_mode,
        expires_in: Duration::from_secs(timeout_secs),
    })
}

async fn request_qr_login_meta(
    client: &reqwest::Client,
    sid: &str,
    normalized_device_id: &str,
) -> Result<QrLoginMeta, QrCreateAttemptError> {
    let resp = client
        .get(QR_LOGIN_URL_ENDPOINT)
        .query(&[
            ("sid", sid),
            ("_json", "true"),
            ("_hasLogo", "true"),
            ("_locale", "zh_CN"),
            ("deviceId", normalized_device_id),
        ])
        .header(ACCEPT, "application/json, text/plain, */*")
        .header(ACCEPT_LANGUAGE, "zh-CN")
        .header(USER_AGENT, qr_user_agent())
        .timeout(QR_CREATE_TIMEOUT)
        .send()
        .await
        .map_err(|err| {
            if err.is_timeout() {
                QrCreateAttemptError::Transport(PassportLoginError::Timeout)
            } else {
                tracing::warn!(is_connect = err.is_connect(), "请求扫码登录二维码接口失败");
                QrCreateAttemptError::Transport(PassportLoginError::NetworkUnavailable)
            }
        })?;

    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    parse_qr_create_response(sid, status, &body)
}

async fn download_qr_image(
    client: &reqwest::Client,
    qr_url: &reqwest::Url,
) -> Result<Vec<u8>, PassportLoginError> {
    let mut resp = client
        .get(qr_url.clone())
        .header(ACCEPT, "image/*,*/*;q=0.8")
        .header(ACCEPT_LANGUAGE, "zh-CN")
        .header(USER_AGENT, qr_user_agent())
        .timeout(QR_IMAGE_TIMEOUT)
        .send()
        .await
        .map_err(|err| {
            if err.is_timeout() {
                PassportLoginError::Timeout
            } else {
                tracing::warn!(is_connect = err.is_connect(), "下载扫码登录二维码图片失败");
                PassportLoginError::NetworkUnavailable
            }
        })?;

    if !resp.status().is_success() {
        tracing::warn!(status = resp.status().as_u16(), "下载二维码图片返回非 2xx 状态");
        return Err(PassportLoginError::QrCreateFailed);
    }

    if let Some(len) = resp.content_length() {
        if len > MAX_QR_IMAGE_BYTES as u64 {
            tracing::warn!(content_length = len, "二维码图片超出大小上限");
            return Err(PassportLoginError::QrCreateFailed);
        }
    }

    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|err| {
        if err.is_timeout() {
            PassportLoginError::Timeout
        } else {
            PassportLoginError::QrCreateFailed
        }
    })? {
        if bytes.len().saturating_add(chunk.len()) > MAX_QR_IMAGE_BYTES {
            tracing::warn!("二维码图片流读取超出 512 KiB 上限");
            return Err(PassportLoginError::QrCreateFailed);
        }
        bytes.extend_from_slice(&chunk);
    }

    Ok(bytes)
}

/// 校验二维码图片字节大小与真实图片头/尺寸，防止伪造魔数或超大载荷流入界面层。
fn validate_qr_image(bytes: &[u8]) -> Result<QrImageFormat, PassportLoginError> {
    if bytes.is_empty() || bytes.len() > MAX_QR_IMAGE_BYTES {
        return Err(PassportLoginError::QrCreateFailed);
    }

    let guessed = image::guess_format(bytes).map_err(|_| PassportLoginError::QrCreateFailed)?;
    match guessed {
        image::ImageFormat::Png => {
            verify_decoded_dimensions(bytes, image::ImageFormat::Png)?;
            Ok(QrImageFormat::Png)
        }
        image::ImageFormat::Jpeg => {
            verify_decoded_dimensions(bytes, image::ImageFormat::Jpeg)?;
            Ok(QrImageFormat::Jpeg)
        }
        image::ImageFormat::Gif => {
            verify_decoded_dimensions(bytes, image::ImageFormat::Gif)?;
            Ok(QrImageFormat::Gif)
        }
        image::ImageFormat::WebP => {
            // `image` crate 未启用 webp 解码特性，此处严格校验 RIFF/WEBP 头与块长度一致性。
            if bytes.len() < 16 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
                return Err(PassportLoginError::QrCreateFailed);
            }
            if !matches!(&bytes[12..16], b"VP8 " | b"VP8L" | b"VP8X") {
                return Err(PassportLoginError::QrCreateFailed);
            }
            let riff_size = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
            if riff_size < 8
                || riff_size
                    .checked_add(8)
                    .is_none_or(|total| total > bytes.len())
            {
                return Err(PassportLoginError::QrCreateFailed);
            }
            Ok(QrImageFormat::Webp)
        }
        _ => Err(PassportLoginError::QrCreateFailed),
    }
}

fn verify_decoded_dimensions(
    bytes: &[u8],
    format: image::ImageFormat,
) -> Result<(), PassportLoginError> {
    let (width, height) = image::ImageReader::with_format(Cursor::new(bytes), format)
        .into_dimensions()
        .map_err(|_| PassportLoginError::QrCreateFailed)?;
    if width == 0 || height == 0 {
        return Err(PassportLoginError::QrCreateFailed);
    }
    Ok(())
}

async fn wait_for_cancel(cancel_rx: &mut watch::Receiver<bool>) {
    if *cancel_rx.borrow() {
        return;
    }
    loop {
        if cancel_rx.changed().await.is_err() {
            return;
        }
        if *cancel_rx.borrow() {
            return;
        }
    }
}

fn extract_location_query_code(headers: &HeaderMap) -> Option<String> {
    let loc = headers.get(LOCATION)?.to_str().ok()?.trim();
    if loc.is_empty() {
        return None;
    }
    let base = reqwest::Url::parse(PASSPORT_ORIGIN).ok()?;
    let url = base.join(loc).ok()?;
    url.query_pairs()
        .find(|(k, _)| k == "code")
        .map(|(_, v)| v.into_owned())
}

fn classify_poll_http_response(
    status: u16,
    headers: &HeaderMap,
    body: &str,
) -> PollHttpClassification {
    match status {
        403 => PollHttpClassification::Cancelled,
        410 => PollHttpClassification::Expired,
        408 | 504 => PollHttpClassification::Pending,
        302 => match extract_location_query_code(headers).as_deref() {
            Some("70024") => PollHttpClassification::Expired,
            _ => PollHttpClassification::ServiceError,
        },
        200 => {
            let Ok(json) = parse_passport_json(status, body) else {
                return PollHttpClassification::ServiceError;
            };
            let mut cookies = BTreeMap::new();
            absorb_set_cookies(headers, &mut cookies);
            let pragma = parse_extension_pragma(headers);

            let code = json_code_string(&json);
            let pass_token = json_exact_string(&json, "passToken")
                .or_else(|| cookies.get("passToken").filter(|s| !s.is_empty()).cloned());
            let user_id = json_exact_string(&json, "userId")
                .or_else(|| cookies.get("userId").filter(|s| !s.is_empty()).cloned());

            match code.as_deref() {
                Some("0") => {
                    if let (Some(user_id), Some(pass_token)) = (user_id, pass_token) {
                        let c_user_id = json_exact_string(&json, "cUserId")
                            .or_else(|| cookies.get("cUserId").cloned())
                            .unwrap_or_default();
                        let location = json_exact_string(&json, "location");
                        let ssecurity = json_exact_string(&json, "ssecurity").or_else(|| {
                            pragma
                                .as_ref()
                                .and_then(|p| json_exact_string(p, "ssecurity"))
                        });
                        let nonce = json_exact_string(&json, "nonce").or_else(|| {
                            pragma.as_ref().and_then(|p| json_exact_string(p, "nonce"))
                        });
                        PollHttpClassification::Authenticated(ScannedAuthPayload {
                            user_id,
                            pass_token,
                            c_user_id,
                            location,
                            ssecurity,
                            nonce,
                            cookies,
                        })
                    } else {
                        PollHttpClassification::Pending
                    }
                }
                None | Some("70001") | Some("10002") => PollHttpClassification::Pending,
                Some("70024") => PollHttpClassification::Expired,
                Some("403") => PollHttpClassification::Cancelled,
                Some(other) => {
                    tracing::warn!(code = other, "扫码轮询返回未分类错误码");
                    PollHttpClassification::ServiceError
                }
            }
        }
        _ => PollHttpClassification::ServiceError,
    }
}

fn parse_phase1_service_login(
    status: u16,
    headers: &HeaderMap,
    body: &str,
) -> Result<Phase1StsMeta, PassportLoginError> {
    let json = parse_passport_json(status, body)?;
    if has_non_empty_url(&json, "notificationUrl") {
        return Err(PassportLoginError::QrVerificationRequired);
    }
    if json_code_string(&json).as_deref() != Some("0") {
        return Err(PassportLoginError::StsFailed);
    }

    let pragma = parse_extension_pragma(headers);
    let location_raw = json_exact_string(&json, "location").ok_or(PassportLoginError::StsFailed)?;
    let location = parse_trusted_sts_url(&location_raw)?;
    let ssecurity = json_exact_string(&json, "ssecurity")
        .or_else(|| {
            pragma
                .as_ref()
                .and_then(|p| json_exact_string(p, "ssecurity"))
        })
        .ok_or(PassportLoginError::StsFailed)?;
    let nonce = json_exact_string(&json, "nonce")
        .or_else(|| pragma.as_ref().and_then(|p| json_exact_string(p, "nonce")))
        .ok_or(PassportLoginError::StsFailed)?;
    let c_user_id = json_exact_string(&json, "cUserId");
    let pass_token = json_exact_string(&json, "passToken");

    Ok(Phase1StsMeta {
        location,
        ssecurity,
        nonce,
        c_user_id,
        pass_token,
    })
}

async fn poll_qr_loop<FPoll, PollFut, FComplete, CompleteFut>(
    session: &QrSession,
    mut cancel_rx: watch::Receiver<bool>,
    timing: PollTiming,
    mut poll_fn: FPoll,
    mut complete_fn: FComplete,
) -> Result<QrPollOutcome, PassportLoginError>
where
    FPoll: FnMut(Duration) -> PollFut,
    PollFut: Future<Output = PollFetchOutcome>,
    FComplete: FnMut(ScannedAuthPayload) -> CompleteFut,
    CompleteFut: Future<Output = Result<XiaomiLoginCredential, PassportLoginError>>,
{
    let mut consecutive_errors: u8 = 0;

    loop {
        if *cancel_rx.borrow() {
            return Ok(QrPollOutcome::Cancelled);
        }

        let now = Instant::now();
        if now >= session.expires_at {
            return Ok(QrPollOutcome::Expired);
        }

        let remaining = session.expires_at.saturating_duration_since(now);
        let request_timeout = match session.poll_mode {
            QrPollMode::Short { .. } => remaining.min(SHORT_POLL_REQUEST_TIMEOUT),
            QrPollMode::Long => remaining.min(LONG_POLL_REQUEST_TIMEOUT),
        };

        let outcome = tokio::select! {
            biased;
            _ = wait_for_cancel(&mut cancel_rx) => return Ok(QrPollOutcome::Cancelled),
            res = poll_fn(request_timeout) => res,
        };

        let pending_backoff = match session.poll_mode {
            QrPollMode::Short { interval } => interval,
            QrPollMode::Long => timing.long_backoff,
        };

        match outcome {
            PollFetchOutcome::Timeout => {
                if Instant::now() >= session.expires_at {
                    return Ok(QrPollOutcome::Expired);
                }
                if !cancelable_sleep(pending_backoff, session.expires_at, &mut cancel_rx).await {
                    return Ok(QrPollOutcome::Cancelled);
                }
            }
            PollFetchOutcome::NetworkError => {
                consecutive_errors = consecutive_errors.saturating_add(1);
                if consecutive_errors >= MAX_CONSECUTIVE_POLL_ERRORS {
                    return Err(PassportLoginError::NetworkUnavailable);
                }
                if !cancelable_sleep(timing.error_backoff, session.expires_at, &mut cancel_rx).await
                {
                    return Ok(QrPollOutcome::Cancelled);
                }
            }
            PollFetchOutcome::Response {
                status,
                headers,
                body,
            } => match classify_poll_http_response(status, &headers, &body) {
                PollHttpClassification::Cancelled => return Ok(QrPollOutcome::Cancelled),
                PollHttpClassification::Expired => return Ok(QrPollOutcome::Expired),
                PollHttpClassification::Pending => {
                    if status == 200 {
                        consecutive_errors = 0;
                    }
                    if !cancelable_sleep(pending_backoff, session.expires_at, &mut cancel_rx).await
                    {
                        return Ok(QrPollOutcome::Cancelled);
                    }
                }
                PollHttpClassification::Authenticated(scanned) => {
                    let cred = tokio::select! {
                        biased;
                        _ = wait_for_cancel(&mut cancel_rx) => return Ok(QrPollOutcome::Cancelled),
                        res = complete_fn(scanned) => res?,
                    };
                    return Ok(QrPollOutcome::Authenticated(cred));
                }
                PollHttpClassification::ServiceError => {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    if consecutive_errors >= MAX_CONSECUTIVE_POLL_ERRORS {
                        return Err(PassportLoginError::ServiceUnavailable);
                    }
                    if !cancelable_sleep(timing.error_backoff, session.expires_at, &mut cancel_rx)
                        .await
                    {
                        return Ok(QrPollOutcome::Cancelled);
                    }
                }
            },
        }
    }
}

/// 在截止时间前执行可取消休眠；返回 `true` 表示正常唤醒或已到期，返回 `false` 表示收到取消信号。
async fn cancelable_sleep(
    duration: Duration,
    expires_at: Instant,
    cancel_rx: &mut watch::Receiver<bool>,
) -> bool {
    if *cancel_rx.borrow() {
        return false;
    }
    let sleep_dur = duration.min(expires_at.saturating_duration_since(Instant::now()));
    if sleep_dur.is_zero() {
        return true;
    }
    tokio::select! {
        biased;
        _ = wait_for_cancel(cancel_rx) => false,
        _ = tokio::time::sleep(sleep_dur) => true,
    }
}

async fn fetch_poll_once(
    client: &reqwest::Client,
    poll_url: &reqwest::Url,
    request_timeout: Duration,
) -> PollFetchOutcome {
    let resp = match client
        .get(poll_url.clone())
        .header(ACCEPT, "application/json, text/plain, */*")
        .header(ACCEPT_LANGUAGE, "zh-CN")
        .header(USER_AGENT, qr_user_agent())
        .timeout(request_timeout)
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(err) if err.is_timeout() => return PollFetchOutcome::Timeout,
        Err(err) => {
            tracing::warn!(is_connect = err.is_connect(), "扫码轮询请求失败");
            return PollFetchOutcome::NetworkError;
        }
    };

    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let body = match resp.text().await {
        Ok(text) => text,
        Err(err) if err.is_timeout() => return PollFetchOutcome::Timeout,
        Err(_) => return PollFetchOutcome::NetworkError,
    };
    PollFetchOutcome::Response {
        status,
        headers,
        body,
    }
}

/// 编排扫码确认后的 STS 换票流程：
/// 当 `session_sid == PRIMARY_SID` 且响应携带 `location`/`ssecurity`/`nonce` 时优先尝试快速 STS；
/// 快速路径任意失败（域名校验失败、重定向或网络错误）时，使用未污染的初始 Cookie 自动回退两阶段换票。
async fn complete_qr_sts_with_fallback<FFast, FastFut, FTwoPhase, TwoPhaseFut>(
    session_sid: &str,
    scanned: ScannedAuthPayload,
    mut fast_sts_fn: FFast,
    mut two_phase_sts_fn: FTwoPhase,
) -> Result<XiaomiLoginCredential, PassportLoginError>
where
    FFast: FnMut(reqwest::Url, String, String, BTreeMap<String, String>) -> FastFut,
    FastFut: Future<Output = Result<XiaomiLoginCredential, PassportLoginError>>,
    FTwoPhase: FnMut(ScannedAuthPayload, BTreeMap<String, String>) -> TwoPhaseFut,
    TwoPhaseFut: Future<Output = Result<XiaomiLoginCredential, PassportLoginError>>,
{
    let mut base_cookies = scanned.cookies.clone();
    if !scanned.c_user_id.is_empty() {
        base_cookies
            .entry("cUserId".to_owned())
            .or_insert_with(|| scanned.c_user_id.clone());
    }

    if session_sid == PRIMARY_SID {
        if let (Some(location_raw), Some(ssecurity), Some(nonce)) = (
            scanned.location.as_deref(),
            scanned.ssecurity.as_deref(),
            scanned.nonce.as_deref(),
        ) {
            match parse_trusted_sts_url(location_raw) {
                Ok(sts_url) => {
                    let fast_cookies = base_cookies.clone();
                    match fast_sts_fn(
                        sts_url,
                        ssecurity.to_owned(),
                        nonce.to_owned(),
                        fast_cookies,
                    )
                    .await
                    {
                        Ok(cred) => return Ok(cred),
                        Err(err) => {
                            tracing::warn!(
                                error = ?err,
                                "扫码快速 STS 换票失败，自动回退两阶段 serviceLogin 换票"
                            );
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        error = ?err,
                        "扫码快速 STS location 校验失败，自动回退两阶段 serviceLogin 换票"
                    );
                }
            }
        }
    }

    two_phase_sts_fn(scanned, base_cookies).await
}

async fn complete_qr_sts(
    client: &reqwest::Client,
    session_sid: &str,
    normalized_device_id: &str,
    scanned: ScannedAuthPayload,
) -> Result<XiaomiLoginCredential, PassportLoginError> {
    let user_id = scanned.user_id.clone();
    let pass_token = scanned.pass_token.clone();
    let c_user_id = scanned.c_user_id.clone();

    complete_qr_sts_with_fallback(
        session_sid,
        scanned,
        |sts_url, ssecurity, nonce, mut fast_cookies| {
            let user_id = user_id.clone();
            let pass_token = pass_token.clone();
            let c_user_id = c_user_id.clone();
            async move {
                follow_sts_redirects(
                    client,
                    sts_url,
                    &user_id,
                    &pass_token,
                    &c_user_id,
                    &ssecurity,
                    &nonce,
                    &mut fast_cookies,
                )
                .await
            }
        },
        |scanned, cookies| {
            complete_two_phase_qr_sts(client, normalized_device_id, scanned, cookies)
        },
    )
    .await
}

/// 两阶段 `miconnect` STS 换票：先调用 `serviceLogin` 获取 `location`/`ssecurity`/`nonce`，再完成 STS 跳转。
async fn complete_two_phase_qr_sts(
    client: &reqwest::Client,
    normalized_device_id: &str,
    scanned: ScannedAuthPayload,
    mut cookies: BTreeMap<String, String>,
) -> Result<XiaomiLoginCredential, PassportLoginError> {
    let mut phase1_cookies = BTreeMap::new();
    phase1_cookies.insert("passToken".to_owned(), scanned.pass_token.clone());
    phase1_cookies.insert("userId".to_owned(), scanned.user_id.clone());
    if !scanned.c_user_id.is_empty() {
        phase1_cookies.insert("cUserId".to_owned(), scanned.c_user_id.clone());
    }
    phase1_cookies.insert("deviceId".to_owned(), normalized_device_id.to_owned());
    phase1_cookies.insert(
        "uDevId".to_owned(),
        compute_u_dev_id(&scanned.user_id, normalized_device_id),
    );
    phase1_cookies.insert("uLocale".to_owned(), "zh_CN".to_owned());
    phase1_cookies.insert("pass_ua".to_owned(), "pc".to_owned());

    let resp = client
        .get(SERVICE_LOGIN_ENDPOINT)
        .query(&[
            ("sid", PRIMARY_SID),
            ("_json", "true"),
            ("_snsNone", "true"),
            ("_locale", "zh_CN"),
        ])
        .header(ACCEPT, "application/json, text/plain, */*")
        .header(ACCEPT_LANGUAGE, "zh-CN")
        .header(USER_AGENT, qr_user_agent())
        .header(COOKIE, format_cookie_header(&phase1_cookies))
        .timeout(STS_REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|err| {
            if err.is_timeout() {
                PassportLoginError::Timeout
            } else {
                PassportLoginError::NetworkUnavailable
            }
        })?;

    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let body = resp.text().await.unwrap_or_default();

    absorb_set_cookies(&headers, &mut cookies);
    let phase1 = parse_phase1_service_login(status, &headers, &body)?;

    let fallback_c_user_id = phase1.c_user_id.unwrap_or(scanned.c_user_id);
    let fallback_pass_token = phase1.pass_token.unwrap_or(scanned.pass_token);

    follow_sts_redirects(
        client,
        phase1.location,
        &scanned.user_id,
        &fallback_pass_token,
        &fallback_c_user_id,
        &phase1.ssecurity,
        &phase1.nonce,
        &mut cookies,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn follow_sts_redirects(
    client: &reqwest::Client,
    mut sts_url: reqwest::Url,
    user_id: &str,
    fallback_pass_token: &str,
    fallback_c_user_id: &str,
    ssecurity: &str,
    nonce: &str,
    cookies: &mut BTreeMap<String, String>,
) -> Result<XiaomiLoginCredential, PassportLoginError> {
    let sign = client_sign(nonce, ssecurity);
    sts_url
        .query_pairs_mut()
        .append_pair("clientSign", &sign)
        .append_pair("_userIdNeedEncrypt", "true");

    cookies.remove("miconnect_serviceToken");
    cookies.remove("serviceToken");

    for hop in 0..=MAX_STS_REDIRECT_HOPS {
        let host = sts_url.host_str().unwrap_or("");
        if sts_url.scheme() != "https"
            || !sts_url.username().is_empty()
            || sts_url.password().is_some()
            || !is_trusted_xiaomi_sts_host(host)
        {
            tracing::warn!("扫码 STS 跳转命中不受信任域名");
            return Err(PassportLoginError::StsFailed);
        }

        let mut req = client
            .get(sts_url.clone())
            .header(ACCEPT, "application/json, text/plain, */*")
            .header(ACCEPT_LANGUAGE, "zh-CN")
            .header(USER_AGENT, qr_user_agent())
            .timeout(STS_REQUEST_TIMEOUT);
        if !cookies.is_empty() {
            req = req.header(COOKIE, format_cookie_header(cookies));
        }

        let resp = req.send().await.map_err(|err| {
            if err.is_timeout() {
                PassportLoginError::Timeout
            } else {
                PassportLoginError::NetworkUnavailable
            }
        })?;
        absorb_set_cookies(resp.headers(), cookies);

        let status = resp.status();
        if status.is_redirection() {
            if hop == MAX_STS_REDIRECT_HOPS {
                tracing::warn!("扫码 STS 跳转次数超过上限");
                return Err(PassportLoginError::StsFailed);
            }
            let next_loc = resp
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .filter(|s| !s.is_empty())
                .ok_or(PassportLoginError::StsFailed)?;
            sts_url = sts_url
                .join(next_loc)
                .map_err(|_| PassportLoginError::StsFailed)?;
            continue;
        }

        if !status.is_success() {
            tracing::warn!(status = status.as_u16(), "扫码 STS 授权返回非 2xx 状态");
            return Err(PassportLoginError::StsFailed);
        }
        break;
    }

    let service_token = cookies
        .get("miconnect_serviceToken")
        .or_else(|| cookies.get("serviceToken"))
        .cloned()
        .unwrap_or_default();
    let c_user_id = cookies
        .get("cUserId")
        .cloned()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_c_user_id.to_owned());
    let pass_token = cookies
        .get("passToken")
        .cloned()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback_pass_token.to_owned());

    if service_token.is_empty() || c_user_id.is_empty() {
        tracing::warn!(
            has_service_token = !service_token.is_empty(),
            has_c_user_id = !c_user_id.is_empty(),
            "扫码 STS 授权未签发完整令牌"
        );
        return Err(PassportLoginError::StsFailed);
    }

    Ok(XiaomiLoginCredential {
        user_id: user_id.to_owned(),
        service_token,
        c_user_id,
        ssecurity: ssecurity.to_owned(),
        pass_token,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn make_test_session(poll_mode: QrPollMode, ttl: Duration) -> QrSession {
        QrSession {
            sid: PRIMARY_SID.to_owned(),
            qr_image_bytes: vec![1, 2, 3],
            qr_image_format: QrImageFormat::Png,
            poll_url: reqwest::Url::parse("https://lp.account.xiaomi.com/longPolling/login")
                .expect("valid test poll url"),
            poll_mode,
            expires_at: Instant::now() + ttl,
            expires_in: ttl,
        }
    }

    fn encode_1x1_image(format: image::ImageFormat) -> Vec<u8> {
        let mut buf = Cursor::new(Vec::new());
        match format {
            image::ImageFormat::Jpeg => {
                let img = image::RgbImage::from_pixel(1, 1, image::Rgb([0, 0, 0]));
                img.write_to(&mut buf, format).expect("encode fixture jpeg");
            }
            _ => {
                let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([0, 0, 0, 255]));
                img.write_to(&mut buf, format)
                    .expect("encode fixture image");
            }
        }
        buf.into_inner()
    }

    fn make_valid_webp_bytes() -> Vec<u8> {
        // 最小合法 RIFF/WEBP (VP8L) 头部：总长 20 字节，RIFF payload 长度 = 12。
        let mut bytes = Vec::with_capacity(20);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(12u32).to_le_bytes());
        bytes.extend_from_slice(b"WEBP");
        bytes.extend_from_slice(b"VP8L");
        bytes.extend_from_slice(&[0u8; 4]);
        bytes
    }

    #[test]
    fn strip_prefix_and_preserve_64bit_signed_nonce_precision() {
        let pos_nonce = "9007199254740993123"; // > 2^53
        let neg_nonce = "-9007199254740993123"; // < -2^53

        let body_pos = format!(
            r#"&&&START&&&{{"code":0,"userId":1234567890123456789,"passToken":"fixture-pass-token","cUserId":"fixture-cuser","location":"https://sts-idm.api.io.mi.com/sts","ssecurity":"fixture-ssec","nonce":{pos_nonce}}}"#
        );
        match classify_poll_http_response(200, &HeaderMap::new(), &body_pos) {
            PollHttpClassification::Authenticated(payload) => {
                assert_eq!(payload.user_id, "1234567890123456789");
                assert_eq!(payload.nonce.as_deref(), Some(pos_nonce));
                assert_eq!(payload.pass_token, "fixture-pass-token");
            }
            other => panic!("expected Authenticated, got {other:?}"),
        }

        let body_neg = format!(
            r#"&&&START&&&{{"code":0,"userId":"fixture-user","passToken":"fixture-pass-token","nonce":{neg_nonce}}}"#
        );
        match classify_poll_http_response(200, &HeaderMap::new(), &body_neg) {
            PollHttpClassification::Authenticated(payload) => {
                assert_eq!(payload.nonce.as_deref(), Some(neg_nonce));
            }
            other => panic!("expected Authenticated, got {other:?}"),
        }
    }

    #[test]
    fn poll_url_priority_and_mode_detection() {
        // 优先级：sl > lp > loginUrl，命中 sl 时进入短轮询模式
        let body_sl = r#"&&&START&&&{
            "code": 0,
            "qr": "/longPolling/qr/fixture.png",
            "sl": "/longPolling/short",
            "lp": "https://lp.account.xiaomi.com/longPolling/long",
            "loginUrl": "https://account.xiaomi.com/longPolling/fallback",
            "timeInterval": 5
        }"#;
        let meta_sl = parse_qr_create_response(PRIMARY_SID, 200, body_sl).expect("parse sl");
        assert_eq!(
            meta_sl.poll_url.as_str(),
            "https://account.xiaomi.com/longPolling/short"
        );
        assert_eq!(
            meta_sl.poll_mode,
            QrPollMode::Short {
                interval: Duration::from_secs(5)
            }
        );

        // 优先级：lp > loginUrl，命中 lp 时进入长轮询模式
        let body_lp = r#"&&&START&&&{
            "code": 0,
            "qr": "https://cdn.mi-img.com/qr/fixture.png",
            "lp": "https://lp.account.xiaomi.com/longPolling/long",
            "loginUrl": "https://account.xiaomi.com/longPolling/fallback"
        }"#;
        let meta_lp = parse_qr_create_response(PRIMARY_SID, 200, body_lp).expect("parse lp");
        assert_eq!(
            meta_lp.poll_url.as_str(),
            "https://lp.account.xiaomi.com/longPolling/long"
        );
        assert_eq!(meta_lp.poll_mode, QrPollMode::Long);

        // 回退到 loginUrl，进入长轮询模式
        let body_login = r#"&&&START&&&{
            "code": 0,
            "qr": "https://account.xiaomi.com/qr/fixture.png",
            "loginUrl": "/longPolling/fallback"
        }"#;
        let meta_login =
            parse_qr_create_response(PRIMARY_SID, 200, body_login).expect("parse loginUrl");
        assert_eq!(
            meta_login.poll_url.as_str(),
            "https://account.xiaomi.com/longPolling/fallback"
        );
        assert_eq!(meta_login.poll_mode, QrPollMode::Long);
    }

    #[test]
    fn timeout_and_time_interval_defaults_and_clamping() {
        let defaults = parse_qr_create_response(
            PRIMARY_SID,
            200,
            r#"{"code":0,"qr":"/qr.png","sl":"/sl"}"#,
        )
        .expect("parse defaults");
        assert_eq!(defaults.expires_in, Duration::from_secs(300));
        assert_eq!(
            defaults.poll_mode,
            QrPollMode::Short {
                interval: Duration::from_secs(1)
            }
        );

        let low = parse_qr_create_response(
            PRIMARY_SID,
            200,
            r#"{"code":0,"qr":"/qr.png","sl":"/sl","timeout":5,"timeInterval":0}"#,
        )
        .expect("parse low clamp");
        assert_eq!(low.expires_in, Duration::from_secs(30));
        assert_eq!(
            low.poll_mode,
            QrPollMode::Short {
                interval: Duration::from_secs(1)
            }
        );

        let high = parse_qr_create_response(
            PRIMARY_SID,
            200,
            r#"{"code":0,"qr":"/qr.png","sl":"/sl","timeout":9999,"timeInterval":120}"#,
        )
        .expect("parse high clamp");
        assert_eq!(high.expires_in, Duration::from_secs(600));
        assert_eq!(
            high.poll_mode,
            QrPollMode::Short {
                interval: Duration::from_secs(30)
            }
        );
    }

    #[test]
    fn timeout_and_time_interval_sl_fallback_and_priority() {
        // timeout 与 timeInterval 缺省时回退到 slTimeout / slTimeInterval
        let absent_fallback = parse_qr_create_response(
            PRIMARY_SID,
            200,
            r#"{"code":0,"qr":"/qr.png","sl":"/sl","slTimeout":180,"slTimeInterval":4}"#,
        )
        .expect("parse absent fallback");
        assert_eq!(absent_fallback.expires_in, Duration::from_secs(180));
        assert_eq!(
            absent_fallback.poll_mode,
            QrPollMode::Short {
                interval: Duration::from_secs(4)
            }
        );

        // timeout 与 timeInterval 为 0 时同样回退到 slTimeout / slTimeInterval
        let zero_fallback = parse_qr_create_response(
            PRIMARY_SID,
            200,
            r#"{"code":0,"qr":"/qr.png","sl":"/sl","timeout":0,"slTimeout":240,"timeInterval":0,"slTimeInterval":6}"#,
        )
        .expect("parse zero fallback");
        assert_eq!(zero_fallback.expires_in, Duration::from_secs(240));
        assert_eq!(
            zero_fallback.poll_mode,
            QrPollMode::Short {
                interval: Duration::from_secs(6)
            }
        );

        // 非零 timeout / timeInterval 优先于 slTimeout / slTimeInterval
        let primary_wins = parse_qr_create_response(
            PRIMARY_SID,
            200,
            r#"{"code":0,"qr":"/qr.png","sl":"/sl","timeout":120,"slTimeout":240,"timeInterval":3,"slTimeInterval":9}"#,
        )
        .expect("parse primary priority");
        assert_eq!(primary_wins.expires_in, Duration::from_secs(120));
        assert_eq!(
            primary_wins.poll_mode,
            QrPollMode::Short {
                interval: Duration::from_secs(3)
            }
        );
    }

    #[test]
    fn untrusted_http_and_credentialed_urls_are_rejected() {
        // Poll URL 仅允许 https 且主机为 account.xiaomi.com 及其子域（含区域分片域名）
        assert_eq!(
            parse_trusted_poll_url("http://account.xiaomi.com/longPolling/login").unwrap_err(),
            PassportLoginError::QrCreateFailed
        );
        assert_eq!(
            parse_trusted_poll_url("https://evil.example.com/longPolling/login").unwrap_err(),
            PassportLoginError::QrCreateFailed
        );
        assert_eq!(
            parse_trusted_poll_url("https://notaccount.xiaomi.com/longPolling/login").unwrap_err(),
            PassportLoginError::QrCreateFailed
        );
        assert_eq!(
            parse_trusted_poll_url("https://account.xiaomi.com.evil.example/lp").unwrap_err(),
            PassportLoginError::QrCreateFailed
        );
        assert_eq!(
            parse_trusted_poll_url("https://user:pass@account.xiaomi.com/lp").unwrap_err(),
            PassportLoginError::QrCreateFailed
        );
        assert!(parse_trusted_poll_url("https://LP.ACCOUNT.XIAOMI.COM/lp").is_ok());
        assert!(
            parse_trusted_poll_url("https://c3.lp.account.xiaomi.com/longPolling/login").is_ok()
        );
        assert!(parse_trusted_poll_url("https://c3.account.xiaomi.com/longPolling/login").is_ok());

        // QR 图片 URL 仅允许受信任小米域名
        assert_eq!(
            parse_trusted_qr_image_url("http://cdn.mi-img.com/qr.png").unwrap_err(),
            PassportLoginError::QrCreateFailed
        );
        assert_eq!(
            parse_trusted_qr_image_url("https://cdn.example.net/qr.png").unwrap_err(),
            PassportLoginError::QrCreateFailed
        );
        assert!(parse_trusted_qr_image_url("https://static.xiaomi.net/qr.png").is_ok());
        assert!(parse_trusted_qr_image_url("https://img.mi-img.com/qr.png").is_ok());
        assert!(parse_trusted_qr_image_url("https://c.mi.com/qr.png").is_ok());

        // STS location 仅允许受信任小米 STS 域名
        assert_eq!(
            parse_trusted_sts_url("http://sts-idm.api.io.mi.com/sts").unwrap_err(),
            PassportLoginError::StsFailed
        );
        assert_eq!(
            parse_trusted_sts_url("https://sts.evil.example/sts").unwrap_err(),
            PassportLoginError::StsFailed
        );
        assert!(parse_trusted_sts_url("https://sts-idm.api.io.mi.com/sts").is_ok());
    }

    #[tokio::test]
    async fn poll_classification_long_pending_and_consecutive_error_threshold() {
        assert!(matches!(
            classify_poll_http_response(403, &HeaderMap::new(), ""),
            PollHttpClassification::Cancelled
        ));
        assert!(matches!(
            classify_poll_http_response(410, &HeaderMap::new(), ""),
            PollHttpClassification::Expired
        ));
        assert!(matches!(
            classify_poll_http_response(408, &HeaderMap::new(), ""),
            PollHttpClassification::Pending
        ));
        assert!(matches!(
            classify_poll_http_response(504, &HeaderMap::new(), ""),
            PollHttpClassification::Pending
        ));

        // Long 模式下早期 200 pending、408、504 与单次 500 均会继续轮询直至认证成功
        let session = make_test_session(QrPollMode::Long, Duration::from_secs(10));
        let (_tx, rx) = watch::channel(false);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let outcome = poll_qr_loop(
            &session,
            rx,
            PollTiming {
                long_backoff: Duration::from_millis(1),
                error_backoff: Duration::from_millis(1),
            },
            move |_| {
                let n = calls_ref.fetch_add(1, Ordering::SeqCst);
                async move {
                    match n {
                        0 => PollFetchOutcome::Response {
                            status: 200,
                            headers: HeaderMap::new(),
                            body: r#"&&&START&&&{"code":70001}"#.to_owned(),
                        },
                        1 => PollFetchOutcome::Response {
                            status: 408,
                            headers: HeaderMap::new(),
                            body: String::new(),
                        },
                        2 => PollFetchOutcome::Response {
                            status: 504,
                            headers: HeaderMap::new(),
                            body: String::new(),
                        },
                        3 => PollFetchOutcome::Response {
                            status: 502,
                            headers: HeaderMap::new(),
                            body: String::new(),
                        },
                        _ => PollFetchOutcome::Response {
                            status: 200,
                            headers: HeaderMap::new(),
                            body: r#"&&&START&&&{"code":0,"userId":"fixture-user","passToken":"fixture-pass"}"#.to_owned(),
                        },
                    }
                }
            },
            |scanned| async move {
                Ok(XiaomiLoginCredential {
                    user_id: scanned.user_id,
                    service_token: "fixture-service-token".to_owned(),
                    c_user_id: "fixture-cuser".to_owned(),
                    ssecurity: "fixture-ssec".to_owned(),
                    pass_token: scanned.pass_token,
                })
            },
        )
        .await
        .expect("poll succeeds");
        assert!(matches!(outcome, QrPollOutcome::Authenticated(_)));
        assert_eq!(calls.load(Ordering::SeqCst), 5);

        // 连续 4 次 5xx 错误触发 ServiceUnavailable
        let (_tx2, rx2) = watch::channel(false);
        let err_calls = Arc::new(AtomicUsize::new(0));
        let err_calls_ref = err_calls.clone();
        let err = poll_qr_loop(
            &session,
            rx2,
            PollTiming {
                long_backoff: Duration::from_millis(1),
                error_backoff: Duration::from_millis(1),
            },
            move |_| {
                err_calls_ref.fetch_add(1, Ordering::SeqCst);
                async {
                    PollFetchOutcome::Response {
                        status: 503,
                        headers: HeaderMap::new(),
                        body: String::new(),
                    }
                }
            },
            |_| async { unreachable!() },
        )
        .await
        .unwrap_err();
        assert_eq!(err, PassportLoginError::ServiceUnavailable);
        assert_eq!(err_calls.load(Ordering::SeqCst), 4);

        // 连续 4 次网络错误触发 NetworkUnavailable
        let (_tx3, rx3) = watch::channel(false);
        let net_err = poll_qr_loop(
            &session,
            rx3,
            PollTiming {
                long_backoff: Duration::from_millis(1),
                error_backoff: Duration::from_millis(1),
            },
            |_| async { PollFetchOutcome::NetworkError },
            |_| async { unreachable!() },
        )
        .await
        .unwrap_err();
        assert_eq!(net_err, PassportLoginError::NetworkUnavailable);
    }

    #[test]
    fn phase1_notification_url_returns_qr_verification_required() {
        let body = r#"&&&START&&&{
            "code": 0,
            "notificationUrl": "https://account.xiaomi.com/identity/authStart?context=fixture"
        }"#;
        let err = parse_phase1_service_login(200, &HeaderMap::new(), body).unwrap_err();
        assert_eq!(err, PassportLoginError::QrVerificationRequired);
    }

    #[test]
    fn image_validation_accepts_valid_formats_and_rejects_corrupt_or_oversized() {
        assert_eq!(
            validate_qr_image(&[]).unwrap_err(),
            PassportLoginError::QrCreateFailed
        );
        assert_eq!(
            validate_qr_image(b"not an image at all").unwrap_err(),
            PassportLoginError::QrCreateFailed
        );
        // 伪造 PNG 魔数但缺少合法 IHDR 尺寸信息
        assert_eq!(
            validate_qr_image(b"\x89PNG\r\n\x1a\nfake-body").unwrap_err(),
            PassportLoginError::QrCreateFailed
        );
        // 超过 512 KiB
        let mut oversized = encode_1x1_image(image::ImageFormat::Png);
        oversized.resize(MAX_QR_IMAGE_BYTES + 1, 0);
        assert_eq!(
            validate_qr_image(&oversized).unwrap_err(),
            PassportLoginError::QrCreateFailed
        );

        assert_eq!(
            validate_qr_image(&encode_1x1_image(image::ImageFormat::Png)).expect("valid png"),
            QrImageFormat::Png
        );
        assert_eq!(
            validate_qr_image(&encode_1x1_image(image::ImageFormat::Jpeg)).expect("valid jpeg"),
            QrImageFormat::Jpeg
        );
        assert_eq!(
            validate_qr_image(&encode_1x1_image(image::ImageFormat::Gif)).expect("valid gif"),
            QrImageFormat::Gif
        );
        assert_eq!(
            validate_qr_image(&make_valid_webp_bytes()).expect("valid webp"),
            QrImageFormat::Webp
        );
    }

    #[tokio::test]
    async fn cancel_rx_immediately_aborts_in_flight_poll() {
        let session = make_test_session(QrPollMode::Long, Duration::from_secs(60));
        let (tx, rx) = watch::channel(false);

        let started = Instant::now();
        let cancel_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = tx.send(true);
        });

        let outcome = poll_qr_loop(
            &session,
            rx,
            PollTiming::production(),
            |_| async {
                // 模拟阻塞中的长轮询请求
                tokio::time::sleep(Duration::from_secs(30)).await;
                PollFetchOutcome::Timeout
            },
            |_| async { unreachable!() },
        )
        .await
        .expect("cancel returns Ok(Cancelled)");

        cancel_task.await.expect("cancel task joined");
        assert!(matches!(outcome, QrPollOutcome::Cancelled));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "cancellation should abort promptly, elapsed={:?}",
            started.elapsed()
        );
    }

    #[test]
    fn normalize_device_id_avoids_double_prefix_and_handles_empty() {
        assert_eq!(normalize_device_id(""), "pc_desktop");
        assert_eq!(normalize_device_id("   !!! "), "pc_desktop");
        assert_eq!(normalize_device_id("pc_"), "pc_desktop");
        assert_eq!(normalize_device_id("fixture-device_01"), "pc_fixture-device_01");
        assert_eq!(normalize_device_id("pc_fixture-device"), "pc_fixture-device");
        assert_eq!(normalize_device_id("pc_pc_fixture"), "pc_fixture");
    }

    #[test]
    fn qr_user_agent_matches_minative_format() {
        let ua = qr_user_agent();
        assert!(ua.starts_with("miNative PC/"));
        assert!(ua.contains("SDKV/1.0.0"));
    }

    #[tokio::test]
    async fn poll_http_200_and_302_code_classification() {
        // HTTP 200 code=0 但缺少 passToken 视为 Pending
        assert!(matches!(
            classify_poll_http_response(
                200,
                &HeaderMap::new(),
                r#"&&&START&&&{"code":0,"userId":"fixture-user"}"#,
            ),
            PollHttpClassification::Pending
        ));
        // HTTP 200 显式等待/超时码 70001 与 10002 视为 Pending
        assert!(matches!(
            classify_poll_http_response(200, &HeaderMap::new(), r#"&&&START&&&{"code":70001}"#),
            PollHttpClassification::Pending
        ));
        assert!(matches!(
            classify_poll_http_response(200, &HeaderMap::new(), r#"&&&START&&&{"code":10002}"#),
            PollHttpClassification::Pending
        ));
        // HTTP 200 code=70024 视为 Expired，code=403 视为 Cancelled
        assert!(matches!(
            classify_poll_http_response(200, &HeaderMap::new(), r#"&&&START&&&{"code":70024}"#),
            PollHttpClassification::Expired
        ));
        assert!(matches!(
            classify_poll_http_response(200, &HeaderMap::new(), r#"&&&START&&&{"code":403}"#),
            PollHttpClassification::Cancelled
        ));

        // HTTP 302 Location 携带 code=70024 视为 Expired，其他视为 ServiceError
        let mut expired_headers = HeaderMap::new();
        expired_headers.insert(
            LOCATION,
            "https://account.xiaomi.com/fe/service/lpLogin/result?code=70024"
                .parse()
                .expect("valid header"),
        );
        assert!(matches!(
            classify_poll_http_response(302, &expired_headers, ""),
            PollHttpClassification::Expired
        ));

        let mut other_302_headers = HeaderMap::new();
        other_302_headers.insert(
            LOCATION,
            "https://account.xiaomi.com/fe/service/lpLogin/result?code=99999"
                .parse()
                .expect("valid header"),
        );
        assert!(matches!(
            classify_poll_http_response(302, &other_302_headers, ""),
            PollHttpClassification::ServiceError
        ));

        // HTTP 200 未知非 0 错误码连续 4 次后触发 ServiceUnavailable
        let session = make_test_session(QrPollMode::Long, Duration::from_secs(10));
        let (_tx, rx) = watch::channel(false);
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let err = poll_qr_loop(
            &session,
            rx,
            PollTiming {
                long_backoff: Duration::from_millis(1),
                error_backoff: Duration::from_millis(1),
            },
            move |_| {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                async {
                    PollFetchOutcome::Response {
                        status: 200,
                        headers: HeaderMap::new(),
                        body: r#"&&&START&&&{"code":70016}"#.to_owned(),
                    }
                }
            },
            |_| async { unreachable!() },
        )
        .await
        .unwrap_err();
        assert_eq!(err, PassportLoginError::ServiceUnavailable);
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    fn make_scanned_payload() -> ScannedAuthPayload {
        let mut cookies = BTreeMap::new();
        cookies.insert("passToken".to_owned(), "fixture-pass-token".to_owned());
        cookies.insert("userId".to_owned(), "fixture-user".to_owned());
        ScannedAuthPayload {
            user_id: "fixture-user".to_owned(),
            pass_token: "fixture-pass-token".to_owned(),
            c_user_id: "fixture-cuser".to_owned(),
            location: Some("https://sts-idm.api.io.mi.com/sts".to_owned()),
            ssecurity: Some("fixture-ssec".to_owned()),
            nonce: Some("123456789".to_owned()),
            cookies,
        }
    }

    #[tokio::test]
    async fn fast_sts_failure_falls_back_to_two_phase_and_preserves_cookies() {
        let fast_calls = Arc::new(AtomicUsize::new(0));
        let two_phase_calls = Arc::new(AtomicUsize::new(0));
        let fast_ref = fast_calls.clone();
        let two_phase_ref = two_phase_calls.clone();

        let cred = complete_qr_sts_with_fallback(
            PRIMARY_SID,
            make_scanned_payload(),
            move |_url, _ssec, _nonce, mut fast_cookies| {
                fast_ref.fetch_add(1, Ordering::SeqCst);
                async move {
                    // 模拟快速路径污染 Cookie 后失败
                    fast_cookies.insert("polluted".to_owned(), "1".to_owned());
                    fast_cookies.remove("cUserId");
                    Err(PassportLoginError::StsFailed)
                }
            },
            move |scanned, cookies| {
                two_phase_ref.fetch_add(1, Ordering::SeqCst);
                async move {
                    assert!(!cookies.contains_key("polluted"));
                    assert_eq!(
                        cookies.get("cUserId").map(String::as_str),
                        Some("fixture-cuser")
                    );
                    Ok(XiaomiLoginCredential {
                        user_id: scanned.user_id,
                        service_token: "fixture-two-phase-st".to_owned(),
                        c_user_id: scanned.c_user_id,
                        ssecurity: "fixture-two-phase-ssec".to_owned(),
                        pass_token: scanned.pass_token,
                    })
                }
            },
        )
        .await
        .expect("fallback succeeds");

        assert_eq!(fast_calls.load(Ordering::SeqCst), 1);
        assert_eq!(two_phase_calls.load(Ordering::SeqCst), 1);
        assert_eq!(cred.service_token, "fixture-two-phase-st");

        // 快速路径 location 域名校验失败时也自动回退两阶段换票
        let mut bad_loc_payload = make_scanned_payload();
        bad_loc_payload.location = Some("https://untrusted.evil.example/sts".to_owned());
        let bad_loc_fast_calls = Arc::new(AtomicUsize::new(0));
        let bad_loc_fast_ref = bad_loc_fast_calls.clone();
        let cred_bad_loc = complete_qr_sts_with_fallback(
            PRIMARY_SID,
            bad_loc_payload,
            move |_url, _ssec, _nonce, _cookies| {
                bad_loc_fast_ref.fetch_add(1, Ordering::SeqCst);
                async { unreachable!("非法 location 不应进入 fast_sts_fn") }
            },
            |scanned, _cookies| async move {
                Ok(XiaomiLoginCredential {
                    user_id: scanned.user_id,
                    service_token: "fixture-bad-loc-fallback-st".to_owned(),
                    c_user_id: scanned.c_user_id,
                    ssecurity: "fixture-ssec".to_owned(),
                    pass_token: scanned.pass_token,
                })
            },
        )
        .await
        .expect("untrusted fast location falls back");
        assert_eq!(bad_loc_fast_calls.load(Ordering::SeqCst), 0);
        assert_eq!(cred_bad_loc.service_token, "fixture-bad-loc-fallback-st");
    }

    #[tokio::test]
    async fn fast_sts_failure_preserves_two_phase_qr_verification_required() {
        let err = complete_qr_sts_with_fallback(
            PRIMARY_SID,
            make_scanned_payload(),
            |_url, _ssec, _nonce, _cookies| async { Err(PassportLoginError::StsFailed) },
            |_scanned, _cookies| async { Err(PassportLoginError::QrVerificationRequired) },
        )
        .await
        .unwrap_err();

        assert_eq!(err, PassportLoginError::QrVerificationRequired);
    }

    #[tokio::test]
    async fn miclaw_sid_skips_fast_sts_path() {
        let fast_calls = Arc::new(AtomicUsize::new(0));
        let two_phase_calls = Arc::new(AtomicUsize::new(0));
        let fast_ref = fast_calls.clone();
        let two_phase_ref = two_phase_calls.clone();

        let cred = complete_qr_sts_with_fallback(
            FALLBACK_SID,
            make_scanned_payload(),
            move |_url, _ssec, _nonce, _cookies| {
                fast_ref.fetch_add(1, Ordering::SeqCst);
                async { unreachable!("miclaw 不应走快速 STS 路径") }
            },
            move |scanned, _cookies| {
                two_phase_ref.fetch_add(1, Ordering::SeqCst);
                async move {
                    Ok(XiaomiLoginCredential {
                        user_id: scanned.user_id,
                        service_token: "fixture-miclaw-st".to_owned(),
                        c_user_id: scanned.c_user_id,
                        ssecurity: "fixture-miclaw-ssec".to_owned(),
                        pass_token: scanned.pass_token,
                    })
                }
            },
        )
        .await
        .expect("miclaw two-phase succeeds");

        assert_eq!(fast_calls.load(Ordering::SeqCst), 0);
        assert_eq!(two_phase_calls.load(Ordering::SeqCst), 1);
        assert_eq!(cred.service_token, "fixture-miclaw-st");
    }
}
