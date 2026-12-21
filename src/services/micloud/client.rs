//! 小米云服务 (`MiCloud`) 纯 Rust 原生客户端与四大业务模块：
//! 1. 查找设备 (`i.mi.com/find/v2..v3`)
//! 2. 云待办 (`noteapi.micloud.xiaomi.net/mic/todo/pc/v1/user/records`)
//! 3. 云笔记 (`noteapi.micloud.xiaomi.net/mic/note/pc/v3.1/user` & `fileapi.micloud.xiaomi.net`)
//! 4. 云相册 (`galleryapi.micloud.xiaomi.net/mic/gallery/pc/v3/user` + KSS 4MB 分块上传下载)

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aes::cipher::{BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use aes::{Aes128, Aes256};
use anyhow::{Context, bail};
use base64::Engine;
use reqwest::header::{COOKIE, CONTENT_TYPE, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use uuid::Uuid;

use super::passport::{
    PASSPORT_UA, exchange_pass_token_for_sid_async, invalidate_cached_cloud_sid,
};

pub const SID_MICLOUD: &str = "micloud";
pub const SID_IMICOM: &str = "i.mi.com";

pub const HOST_GALLERY: &str = "https://galleryapi.micloud.xiaomi.net";
pub const HOST_NOTE: &str = "https://noteapi.micloud.xiaomi.net";
pub const HOST_FILE: &str = "https://fileapi.micloud.xiaomi.net";
pub const HOST_IMICOM: &str = "https://i.mi.com";
pub const HOST_RELOCATION: &str = "https://g.interconnectapi.micloud.xiaomi.net";

const MICLOUD_AES_IV: &[u8; 16] = b"0102030405060708";
const KSS_BLOCK_SIZE: usize = 4 * 1024 * 1024;

pub const FIND_CMD_RING: i32 = 6;
pub const FIND_CMD_STOP_RING: i32 = 7;
pub const FIND_CMD_LOST_MODE: i32 = 32;
pub const FIND_CMD_WIPE: i32 = 33;
pub const FIND_CMD_LOCATE: i32 = 34;
pub const FIND_CMD_CANCEL_LOST_MODE: i32 = 35;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// `xiaomiApiCrypto.ts`: AES-128-CBC / AES-256-CBC PKCS#7 加密 + Base64 编码
pub fn micloud_encrypt_param(plaintext: &str, ssecurity_b64: &str) -> anyhow::Result<String> {
    let key = base64::engine::general_purpose::STANDARD
        .decode(ssecurity_b64.trim())
        .context("解码 ssecurity Base64 失败")?;
    let raw = plaintext.as_bytes();
    let pad_len = 16 - (raw.len() % 16);
    let mut buf = Vec::with_capacity(raw.len() + pad_len);
    buf.extend_from_slice(raw);
    buf.resize(raw.len() + pad_len, pad_len as u8);

    let mut prev = *MICLOUD_AES_IV;
    match key.len() {
        16 => {
            let cipher = Aes128::new_from_slice(&key).expect("16-byte AES-128 key");
            for chunk in buf.chunks_exact_mut(16) {
                for i in 0..16 {
                    chunk[i] ^= prev[i];
                }
                let block: &mut [u8; 16] = chunk.try_into().expect("16-byte block");
                cipher.encrypt_block(block.into());
                prev.copy_from_slice(chunk);
            }
        }
        32 => {
            let cipher = Aes256::new_from_slice(&key).expect("32-byte AES-256 key");
            for chunk in buf.chunks_exact_mut(16) {
                for i in 0..16 {
                    chunk[i] ^= prev[i];
                }
                let block: &mut [u8; 16] = chunk.try_into().expect("16-byte block");
                cipher.encrypt_block(block.into());
                prev.copy_from_slice(chunk);
            }
        }
        other => bail!("不支持的 ssecurity 密钥长度: {other} bytes"),
    }
    Ok(base64::engine::general_purpose::STANDARD.encode(buf))
}

/// `xiaomiApiCrypto.ts`: Base64 解码 + AES-128-CBC / AES-256-CBC PKCS#7 解密
pub fn micloud_decrypt_response(ciphertext_b64: &str, ssecurity_b64: &str) -> anyhow::Result<String> {
    let key = base64::engine::general_purpose::STANDARD
        .decode(ssecurity_b64.trim())
        .context("解码 ssecurity Base64 失败")?;
    let mut out = base64::engine::general_purpose::STANDARD
        .decode(ciphertext_b64.trim())
        .context("解码响应密文 Base64 失败")?;
    if out.is_empty() || out.len() % 16 != 0 {
        bail!("无效的 AES-CBC 密文长度: {}", out.len());
    }

    let mut prev = *MICLOUD_AES_IV;
    match key.len() {
        16 => {
            let cipher = Aes128::new_from_slice(&key).expect("16-byte AES-128 key");
            for chunk in out.chunks_exact_mut(16) {
                let mut next_prev = [0u8; 16];
                next_prev.copy_from_slice(chunk);
                let block: &mut [u8; 16] = chunk.try_into().expect("16-byte block");
                cipher.decrypt_block(block.into());
                for i in 0..16 {
                    chunk[i] ^= prev[i];
                }
                prev = next_prev;
            }
        }
        32 => {
            let cipher = Aes256::new_from_slice(&key).expect("32-byte AES-256 key");
            for chunk in out.chunks_exact_mut(16) {
                let mut next_prev = [0u8; 16];
                next_prev.copy_from_slice(chunk);
                let block: &mut [u8; 16] = chunk.try_into().expect("16-byte block");
                cipher.decrypt_block(block.into());
                for i in 0..16 {
                    chunk[i] ^= prev[i];
                }
                prev = next_prev;
            }
        }
        other => bail!("不支持的 ssecurity 密钥长度: {other} bytes"),
    }

    let pad = *out.last().unwrap() as usize;
    if pad == 0 || pad > 16 || pad > out.len() {
        bail!("无效的 PKCS#7 填充长度: {pad}");
    }
    for &b in &out[out.len() - pad..] {
        if b as usize != pad {
            bail!("PKCS#7 填充字节校验失败");
        }
    }
    out.truncate(out.len() - pad);
    String::from_utf8(out).context("解密后响应不是有效 UTF-8")
}

/// `xiaomiApiCrypto.ts` (`genSignature`):
/// `Base64(SHA1(METHOD & pathname & sorted(k=v, excluding _nonce) & ssecurity))`
pub fn micloud_gen_signature(
    method: &str,
    pathname: &str,
    encrypted_params: &BTreeMap<String, String>,
    ssecurity: &str,
) -> String {
    let mut parts = Vec::with_capacity(encrypted_params.len() + 3);
    parts.push(method.to_ascii_uppercase());
    parts.push(pathname.to_string());
    for (k, v) in encrypted_params {
        if k == "_nonce" {
            continue;
        }
        parts.push(format!("{k}={v}"));
    }
    parts.push(ssecurity.to_string());
    let joined = parts.join("&");
    let digest = Sha1::digest(joined.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(digest)
}

/// `xiaomiApiCrypto.ts` (`encryptParams`):
/// 除 `_` 开头的参数外全部 AES-CBC 加密，并计算 `signature`。
pub fn micloud_prepare_params(
    method: &str,
    pathname: &str,
    params: &BTreeMap<String, String>,
    ssecurity: &str,
) -> anyhow::Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for (k, v) in params {
        if k.starts_with('_') {
            out.insert(k.clone(), v.clone());
        } else {
            out.insert(k.clone(), micloud_encrypt_param(v, ssecurity)?);
        }
    }
    let sig = micloud_gen_signature(method, pathname, &out, ssecurity);
    out.insert("signature".to_string(), sig);
    Ok(out)
}

// ============================================================================
// 数据模型 (Models for UI & Local Cache)
// ============================================================================

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudQuotaView {
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub gallery_used_bytes: u64,
    pub dc: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CloudFindDeviceView {
    pub fid: String,
    pub user_id: String,
    pub device_type: String,
    pub device_category: String,
    pub model_name: String,
    pub display_name: String,
    pub online: bool,
    pub battery_level: Option<i32>,
    pub battery_charging: bool,
    pub address: String,
    pub area: String,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    pub accuracy: Option<f64>,
    pub location_update_time: i64,
    pub can_ring: bool,
    pub can_stop_ring: bool,
    pub can_locate: bool,
    pub can_lost_mode: bool,
    pub default_component_id: i32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudTodoView {
    pub sync_id: String,
    pub e_tag: String,
    pub entity_id: i64,
    pub title: String,
    pub content: String,
    pub is_finish: bool,
    pub finish_time: i64,
    pub remind_time: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub sort_order: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudNoteFolderView {
    pub sync_id: String,
    pub sync_tag: String,
    pub name: String,
    pub modify_date: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudNoteView {
    pub sync_id: String,
    pub sync_tag: String,
    pub uuid: String,
    pub subject: String,
    pub content: String,
    pub snippet: String,
    pub folder_id: String,
    pub folder_name: String,
    pub note_type: String,
    pub create_date: i64,
    pub modify_date: i64,
    pub color_id: i32,
    pub sticky_time: i64,
    #[serde(default)]
    pub deleted_at: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudAlbumView {
    pub album_id: String,
    pub tag: String,
    pub name: String,
    pub count: usize,
    pub updated_at: i64,
    pub is_system: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudMediaView {
    pub file_id: String,
    pub tag: String,
    pub file_name: String,
    pub media_type: String, // "image" | "video"
    pub mime_type: String,
    pub size: u64,
    pub sha1: String,
    pub group_id: String,
    pub album_name: String,
    pub date_taken: i64,
    pub date_modified: i64,
    pub duration: i64,
    #[serde(default)]
    pub delete_time: i64,
    pub small_thumb_url: String,
    pub large_thumb_url: String,
    pub local_thumb_path: Option<PathBuf>,
    pub local_download_path: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudTransferTaskView {
    pub task_id: String,
    pub file_name: String,
    pub size: u64,
    pub is_upload: bool,
    pub status: String, // "transferring" | "completed" | "failed"
    pub finished_at: i64,
    pub local_path: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CloudSnapshot {
    pub user_id: String,
    pub synced_at_ms: i64,
    pub e2ee_enabled: bool,
    pub quota: CloudQuotaView,
    pub find_devices: Vec<CloudFindDeviceView>,
    pub todos: Vec<CloudTodoView>,
    pub note_folders: Vec<CloudNoteFolderView>,
    pub notes: Vec<CloudNoteView>,
    pub albums: Vec<CloudAlbumView>,
    pub medias: Vec<CloudMediaView>,
    #[serde(default)]
    pub deleted_notes: Vec<CloudNoteView>,
    #[serde(default)]
    pub deleted_medias: Vec<CloudMediaView>,
    #[serde(default)]
    pub transfers: Vec<CloudTransferTaskView>,
}

// ============================================================================
// 本地快照缓存与缩略图缓存路径
// ============================================================================

fn cloud_snapshot_cache_path(user_id: &str) -> PathBuf {
    crate::paths::default_data_directory()
        .join("xiaomi")
        .join(format!("micloud_snapshot_{user_id}.json"))
}

pub fn micloud_thumbs_dir() -> PathBuf {
    let dir = crate::paths::default_data_directory()
        .join("xiaomi")
        .join("micloud_thumbs");
    let _ = fs::create_dir_all(&dir);
    dir
}

pub fn load_cached_cloud_snapshot(user_id: &str) -> Option<CloudSnapshot> {
    if user_id.trim().is_empty() || user_id == "未登录" {
        return None;
    }
    let raw = fs::read_to_string(cloud_snapshot_cache_path(user_id)).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn save_cached_cloud_snapshot(snap: &CloudSnapshot) {
    if snap.user_id.trim().is_empty() {
        return;
    }
    let path = cloud_snapshot_cache_path(&snap.user_id);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string(snap) {
        let _ = fs::write(&path, text);
    }
}

// ============================================================================
// MiCloud 核心客户端 (`sid=micloud` & `sid=i.mi.com`)
// ============================================================================

#[derive(Clone)]
pub struct MiCloudAccountClient {
    pub user_id: String,
    pub pass_token: String,
    pub c_user_id: String,
    pub e2ee_enabled: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl MiCloudAccountClient {
    pub fn new(user_id: String, pass_token: String, c_user_id: String) -> Self {
        Self {
            user_id,
            pass_token,
            c_user_id,
            e2ee_enabled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    fn build_http_client(timeout_secs: u64) -> anyhow::Result<reqwest::Client> {
        crate::tls::client_builder()
            .timeout(Duration::from_secs(timeout_secs))
            .build()
            .context("构建小米云 HTTP 客户端失败")
    }

    /// 发送 `sid=micloud` AES-CBC 加密签名请求，自动处理：
    /// - 401 Token 过期重刷
    /// - HTTP / JSON `308` 跨数据中心重定向 (`redirectUrl` / `redirectHost`)
    /// - `code == 80005` (`E2EE_STATE_MISMATCH`) 自动翻转 `X-E2EE-STATUS` 重试
    pub async fn micloud_request(
        &self,
        method: &str,
        default_host: &str,
        path_or_url: &str,
        params: &BTreeMap<String, String>,
    ) -> anyhow::Result<Value> {
        let client = Self::build_http_client(20)?;
        let mut current_url = if path_or_url.starts_with("http://") || path_or_url.starts_with("https://") {
            path_or_url.to_string()
        } else {
            format!("{default_host}{path_or_url}")
        };

        let mut force_refresh = false;
        for _attempt in 0..4 {
            let sid_tok = exchange_pass_token_for_sid_async(
                &self.user_id,
                &self.pass_token,
                &self.c_user_id,
                SID_MICLOUD,
                force_refresh,
            )
            .await?;
            force_refresh = false;

            let parsed_url = reqwest::Url::parse(&current_url).context("解析小米云请求 URL 失败")?;
            let pathname = parsed_url.path().to_string();
            let signed_params =
                micloud_prepare_params(method, &pathname, params, &sid_tok.ssecurity)?;

            let cookie = format!(
                "userId={}; cUserId={}; serviceToken={}",
                sid_tok.user_id, sid_tok.c_user_id, sid_tok.service_token
            );
            let e2ee_hdr = if self.e2ee_enabled.load(std::sync::atomic::Ordering::Relaxed) {
                "true"
            } else {
                "false"
            };

            let req_builder = if method.eq_ignore_ascii_case("GET") {
                let mut u = parsed_url.clone();
                {
                    let mut qp = u.query_pairs_mut();
                    for (k, v) in &signed_params {
                        qp.append_pair(k, v);
                    }
                }
                client.get(u)
            } else {
                client
                    .post(parsed_url.clone())
                    .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .form(&signed_params)
            };

            let resp = req_builder
                .header(USER_AGENT, PASSPORT_UA)
                .header(COOKIE, cookie)
                .header("X-XIAOMI-SUPPORT-REDIRECT", "true")
                .header("X-E2EE", "1.0.0.0")
                .header("X-E2EE-STATUS", e2ee_hdr)
                .send()
                .await
                .with_context(|| format!("小米云请求失败: {method} {pathname}"))?;

            let status = resp.status();
            let raw_text = resp.text().await.unwrap_or_default();

            if status.as_u16() == 401 {
                invalidate_cached_cloud_sid(&self.user_id, SID_MICLOUD);
                force_refresh = true;
                continue;
            }

            let decrypted = match micloud_decrypt_response(&raw_text, &sid_tok.ssecurity) {
                Ok(plain) => plain,
                Err(_) => raw_text.clone(),
            };
            let cleaned = decrypted
                .trim()
                .strip_prefix("@json:")
                .unwrap_or(decrypted.trim());

            let json_val: Value = serde_json::from_str(cleaned).with_context(|| {
                format!(
                    "解析小米云响应 JSON 失败 (HTTP {}): {}",
                    status.as_u16(),
                    cleaned.chars().take(160).collect::<String>()
                )
            })?;

            let code = json_val.get("code").and_then(Value::as_i64).unwrap_or(-1);
            if code == 308 {
                if let Some(redirect_url) = json_val
                    .get("data")
                    .and_then(|d| d.get("redirectUrl"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    current_url = if let Some(rest) = redirect_url.strip_prefix("http://") {
                        format!("https://{rest}")
                    } else {
                        redirect_url.to_string()
                    };
                    continue;
                }
                if let Some(redirect_host) = json_val
                    .get("data")
                    .and_then(|d| d.get("redirectHost"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let host_prefix = if redirect_host.starts_with("http://")
                        || redirect_host.starts_with("https://")
                    {
                        redirect_host.to_string()
                    } else {
                        format!("https://{redirect_host}")
                    };
                    current_url = format!("{host_prefix}{pathname}");
                    continue;
                }
            }

            // E2EE_STATE_MISMATCH (80005)
            if code == 80005 {
                let prev = self.e2ee_enabled.load(std::sync::atomic::Ordering::Relaxed);
                self.e2ee_enabled
                    .store(!prev, std::sync::atomic::Ordering::Relaxed);
                continue;
            }

            if !status.is_success() || code != 0 {
                let desc = json_val
                    .get("description")
                    .or_else(|| json_val.get("reason"))
                    .and_then(Value::as_str)
                    .unwrap_or("未知云端错误");
                bail!("小米云接口返回错误 ({desc}, code={code})");
            }

            return Ok(json_val.get("data").cloned().unwrap_or(Value::Null));
        }

        bail!("小米云请求超过最大重试次数: {method} {path_or_url}")
    }

    /// 发送 `sid=i.mi.com` 请求（用于查找设备与 E2EE 密钥服务）
    pub async fn imicom_request(
        &self,
        method: &str,
        path_or_url: &str,
        query: &BTreeMap<String, String>,
        post_form: Option<&BTreeMap<String, String>>,
    ) -> anyhow::Result<Value> {
        let client = Self::build_http_client(20)?;
        let mut current_url = if path_or_url.starts_with("http://") || path_or_url.starts_with("https://") {
            path_or_url.to_string()
        } else {
            format!("{HOST_IMICOM}{path_or_url}")
        };

        let mut force_refresh = false;
        for _attempt in 0..4 {
            let sid_tok = exchange_pass_token_for_sid_async(
                &self.user_id,
                &self.pass_token,
                &self.c_user_id,
                SID_IMICOM,
                force_refresh,
            )
            .await?;
            force_refresh = false;

            let mut parsed_url =
                reqwest::Url::parse(&current_url).context("解析 i.mi.com URL 失败")?;
            let pathname = parsed_url.path().to_string();
            if !query.is_empty() {
                let mut qp = parsed_url.query_pairs_mut();
                for (k, v) in query {
                    qp.append_pair(k, v);
                }
            }

            let cookie = format!(
                "userId={}; serviceToken={}",
                sid_tok.user_id, sid_tok.service_token
            );

            let req_builder = if method.eq_ignore_ascii_case("POST") {
                let mut form_map = post_form.cloned().unwrap_or_default();
                form_map.insert("serviceToken".to_string(), sid_tok.service_token.clone());
                client
                    .post(parsed_url)
                    .header(CONTENT_TYPE, "application/x-www-form-urlencoded; charset=UTF-8")
                    .form(&form_map)
            } else {
                client.get(parsed_url)
            };

            let resp = req_builder
                .header(USER_AGENT, PASSPORT_UA)
                .header(COOKIE, cookie)
                .send()
                .await
                .with_context(|| format!("请求 i.mi.com 失败: {method} {pathname}"))?;

            let status = resp.status();
            if status.as_u16() == 401 {
                invalidate_cached_cloud_sid(&self.user_id, SID_IMICOM);
                force_refresh = true;
                continue;
            }
            let text = resp.text().await.unwrap_or_default();
            let json_val: Value = serde_json::from_str(text.trim()).with_context(|| {
                format!(
                    "解析 i.mi.com JSON 失败 (HTTP {}): {}",
                    status.as_u16(),
                    text.chars().take(160).collect::<String>()
                )
            })?;

            let code = json_val.get("code").and_then(Value::as_i64).unwrap_or(-1);
            if code == 308 {
                if let Some(redirect_url) = json_val
                    .get("data")
                    .and_then(|d| d.get("redirectUrl"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if let Ok(target) = reqwest::Url::parse(redirect_url) {
                        if let Some(host) = target.host_str() {
                            current_url = format!("https://{host}{pathname}");
                            continue;
                        }
                    }
                }
                if let Some(redirect_host) = json_val
                    .get("data")
                    .and_then(|d| d.get("redirectHost"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    current_url = format!("https://{redirect_host}{pathname}");
                    continue;
                }
            }

            if !status.is_success() || code != 0 {
                let desc = json_val
                    .get("description")
                    .or_else(|| json_val.get("reason"))
                    .and_then(Value::as_str)
                    .unwrap_or("未知错误");
                bail!("i.mi.com 接口错误 ({desc}, code={code})");
            }

            return Ok(json_val.get("data").cloned().unwrap_or(Value::Null));
        }

        bail!("i.mi.com 请求超过最大重试次数: {method} {path_or_url}")
    }

    // ========================================================================
    // 0. 云空间配额与数据中心状态 (`Quota` & `Relocation`)
    // ========================================================================

    pub async fn fetch_quota(&self) -> anyhow::Result<CloudQuotaView> {
        let mut out = CloudQuotaView::default();
        if let Ok(reloc) = self
            .micloud_request(
                "GET",
                HOST_RELOCATION,
                "/mic/redirect/v1/user/relocation",
                &BTreeMap::new(),
            )
            .await
        {
            out.dc = reloc
                .get("DC")
                .and_then(Value::as_str)
                .unwrap_or("CN")
                .to_string();
        }
        let data = self
            .micloud_request(
                "GET",
                HOST_GALLERY,
                "/mic/gallery/pc/v3/user/quota",
                &BTreeMap::new(),
            )
            .await?;
        out.total_bytes = data
            .get("Total")
            .or_else(|| data.get("total"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        out.used_bytes = data
            .get("Used")
            .or_else(|| data.get("used"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        out.gallery_used_bytes = data
            .get("GalleryUsed")
            .or_else(|| data.get("galleryUsed"))
            .or_else(|| data.get("ImageUsed"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        Ok(out)
    }

    // ========================================================================
    // 1. 查找设备 (`FindDevice`: `https://i.mi.com`)
    // ========================================================================

    pub async fn list_find_devices(&self) -> anyhow::Result<Vec<CloudFindDeviceView>> {
        let mut all_devices = Vec::new();
        let mut next_token: Option<String> = None;
        for _page in 0..10 {
            let mut q = BTreeMap::new();
            q.insert("ts".to_string(), now_ms().to_string());
            if let Some(ref tok) = next_token {
                q.insert("token".to_string(), tok.clone());
            }
            let data = self
                .imicom_request("GET", "/find/v2/apple/device/status/list", &q, None)
                .await?;
            if let Some(arr) = data.get("deviceList").and_then(Value::as_array) {
                for item in arr {
                    if let Some(dev) = parse_find_device_item(item) {
                        all_devices.push(dev);
                    }
                }
            }
            let has_more = data.get("hasMore").and_then(Value::as_bool).unwrap_or(false);
            let tok = data
                .get("nextToken")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if !has_more || tok.is_none() {
                break;
            }
            next_token = tok;
        }
        Ok(all_devices)
    }

    pub async fn get_find_device_status(
        &self,
        target_user_id: &str,
        target_fid: &str,
        force_refresh: bool,
    ) -> anyhow::Result<CloudFindDeviceView> {
        let mut q = BTreeMap::new();
        q.insert("ts".to_string(), now_ms().to_string());
        q.insert("targetUserId".to_string(), target_user_id.to_string());
        q.insert("targetFid".to_string(), target_fid.to_string());
        q.insert(
            "syncMode".to_string(),
            if force_refresh { "2" } else { "0" }.to_string(),
        );
        let data = self
            .imicom_request("GET", "/find/v3/device/status", &q, None)
            .await?;
        parse_find_device_item(&data).context("解析查找设备状态响应失败")
    }

    pub async fn send_find_device_command(
        &self,
        target_user_id: &str,
        target_fid: &str,
        component_id: i32,
        command_type: i32,
    ) -> anyhow::Result<()> {
        let mut form = BTreeMap::new();
        form.insert("targetUserId".to_string(), target_user_id.to_string());
        form.insert("targetFid".to_string(), target_fid.to_string());
        form.insert("targetComponentId".to_string(), component_id.to_string());
        form.insert("commandType".to_string(), command_type.to_string());
        form.insert("fromDeviceName".to_string(), "XiaomiInterconnect".to_string());
        let _ = self
            .imicom_request("POST", "/find/v2/device/command/send", &BTreeMap::new(), Some(&form))
            .await?;
        Ok(())
    }

    // ========================================================================
    // 2. 云待办 (`Todo`: `https://noteapi.micloud.xiaomi.net/mic/todo/pc/v1/user/records`)
    // ========================================================================

    pub async fn list_todos(&self) -> anyhow::Result<Vec<CloudTodoView>> {
        let mut todos_by_id = BTreeMap::<String, CloudTodoView>::new();
        let mut sync_token: Option<String> = None;
        for _page in 0..20 {
            let mut params = BTreeMap::new();
            params.insert("limit".to_string(), "100".to_string());
            if let Some(ref tok) = sync_token {
                params.insert("syncToken".to_string(), tok.clone());
            }
            let data = self
                .micloud_request("GET", HOST_NOTE, "/mic/todo/pc/v1/user/records", &params)
                .await?;
            if let Some(records) = data.get("records").and_then(Value::as_array) {
                for rec in records {
                    let status = rec.get("status").and_then(Value::as_str).unwrap_or("normal");
                    let id = json_val_to_string(rec.get("id"));
                    if id.is_empty() {
                        continue;
                    }
                    if status == "deleted" || status == "purged" {
                        todos_by_id.remove(&id);
                        continue;
                    }
                    if let Some(todo) = parse_todo_record(rec) {
                        todos_by_id.insert(id, todo);
                    }
                }
            }
            let has_more = data
                .get("hasMore")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let next_tok = data
                .get("syncToken")
                .and_then(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                })
                .filter(|s| !s.is_empty());
            if !has_more || next_tok.is_none() || next_tok == sync_token {
                break;
            }
            sync_token = next_tok;
        }
        let mut list: Vec<CloudTodoView> = todos_by_id.into_values().collect();
        list.sort_by(|a, b| {
            a.is_finish
                .cmp(&b.is_finish)
                .then_with(|| b.updated_at.cmp(&a.updated_at))
        });
        Ok(list)
    }

    pub async fn create_todo(&self, title: &str) -> anyhow::Result<CloudTodoView> {
        let now = now_ms();
        let entity_id = (now % 1_000_000_000).max(1);
        let sort_order = 2_097_152i64;
        let record = build_todo_record_json(
            title,
            title,
            false,
            0,
            0,
            sort_order,
            now,
            now,
            entity_id,
        );
        let mut params = BTreeMap::new();
        params.insert("record".to_string(), record.to_string());
        let data = self
            .micloud_request("POST", HOST_NOTE, "/mic/todo/pc/v1/user/records", &params)
            .await?;
        let srv_rec = data
            .get("record")
            .or_else(|| data.get("conflictRecord"))
            .unwrap_or(&data);
        Ok(parse_todo_record(srv_rec).unwrap_or_else(|| CloudTodoView {
            sync_id: json_val_to_string(srv_rec.get("id")),
            e_tag: json_val_to_string(srv_rec.get("eTag")),
            entity_id,
            title: title.to_string(),
            content: title.to_string(),
            is_finish: false,
            finish_time: 0,
            remind_time: 0,
            created_at: now,
            updated_at: now,
            sort_order,
        }))
    }

    pub async fn update_todo(
        &self,
        item: &CloudTodoView,
        new_title: &str,
        is_finish: bool,
    ) -> anyhow::Result<CloudTodoView> {
        let now = now_ms();
        let finish_time = if is_finish { now } else { 0 };
        let record = build_todo_record_json(
            new_title,
            new_title,
            is_finish,
            finish_time,
            item.remind_time,
            item.sort_order.max(1_048_576),
            item.created_at.max(1),
            now,
            item.entity_id.max(1),
        );
        let mut params = BTreeMap::new();
        params.insert("eTag".to_string(), item.e_tag.clone());
        params.insert("record".to_string(), record.to_string());
        let path = format!("/mic/todo/pc/v1/user/records/{}/update", item.sync_id);
        let data = self
            .micloud_request("POST", HOST_NOTE, &path, &params)
            .await?;
        let srv_rec = data
            .get("record")
            .or_else(|| data.get("conflictRecord"))
            .unwrap_or(&data);
        let mut updated = item.clone();
        updated.title = new_title.to_string();
        updated.content = new_title.to_string();
        updated.is_finish = is_finish;
        updated.finish_time = finish_time;
        updated.updated_at = now;
        let new_etag = json_val_to_string(srv_rec.get("eTag"));
        if !new_etag.is_empty() {
            updated.e_tag = new_etag;
        }
        Ok(updated)
    }

    pub async fn delete_todo(&self, sync_id: &str, e_tag: &str) -> anyhow::Result<()> {
        let mut params = BTreeMap::new();
        params.insert("eTag".to_string(), e_tag.to_string());
        let path = format!("/mic/todo/pc/v1/user/records/{sync_id}/delete");
        let _ = self
            .micloud_request("POST", HOST_NOTE, &path, &params)
            .await?;
        Ok(())
    }

    // ========================================================================
    // 3. 云笔记 (`Note`: `https://noteapi.micloud.xiaomi.net/mic/note/pc/v3.1/user`)
    // ========================================================================

    pub async fn list_notes_and_folders(
        &self,
    ) -> anyhow::Result<(Vec<CloudNoteFolderView>, Vec<CloudNoteView>)> {
        let mut folders_map = BTreeMap::<String, CloudNoteFolderView>::new();
        let mut notes_map = BTreeMap::<String, CloudNoteView>::new();
        let mut sync_tag = "0".to_string();
        let mut sync_extra_info = String::new();

        for _page in 0..30 {
            let mut params = BTreeMap::new();
            params.insert("syncTag".to_string(), sync_tag.clone());
            params.insert("limit".to_string(), "50".to_string());
            if !sync_extra_info.is_empty() {
                params.insert("syncExtraInfo".to_string(), sync_extra_info.clone());
            }
            let data = self
                .micloud_request("GET", HOST_NOTE, "/mic/note/pc/v3.1/user/full", &params)
                .await?;
            if let Some(entries) = data.get("entries").and_then(Value::as_array) {
                for entry in entries {
                    let entry_type = entry.get("type").and_then(Value::as_str).unwrap_or("");
                    let status = entry
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("normal");
                    let id = json_val_to_string(entry.get("id"));
                    let tag = json_val_to_string(entry.get("tag"));
                    if id.is_empty() {
                        continue;
                    }
                    if entry_type == "folder" {
                        if status == "deleted" || status == "purged" {
                            folders_map.remove(&id);
                        } else {
                            folders_map.insert(
                                id.clone(),
                                CloudNoteFolderView {
                                    sync_id: id,
                                    sync_tag: tag,
                                    name: entry
                                        .get("subject")
                                        .and_then(Value::as_str)
                                        .unwrap_or("未命名文件夹")
                                        .to_string(),
                                    modify_date: entry
                                        .get("modifyDate")
                                        .and_then(Value::as_i64)
                                        .unwrap_or(0),
                                },
                            );
                        }
                    } else if matches!(entry_type, "mdNote" | "note" | "mindMap" | "handNote") {
                        let folder_id = json_val_to_string(entry.get("folderId"));
                        if folder_id == "2" || status == "deleted" || status == "purged" {
                            notes_map.remove(&id);
                            continue;
                        }
                        notes_map.insert(id.clone(), parse_note_entry(entry, &id, &tag));
                    }
                }
            }
            let last_page = data
                .get("lastPage")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let next_tag = json_val_to_string(data.get("syncTag"));
            sync_extra_info = data
                .get("syncExtraInfo")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if last_page || next_tag.is_empty() || next_tag == sync_tag {
                break;
            }
            sync_tag = next_tag;
        }

        let mut folders: Vec<CloudNoteFolderView> = folders_map.values().cloned().collect();
        folders.sort_by(|a, b| b.modify_date.cmp(&a.modify_date));

        let mut notes: Vec<CloudNoteView> = notes_map
            .into_values()
            .map(|mut n| {
                n.folder_name = if n.folder_id.is_empty() || n.folder_id == "0" {
                    "未分类".to_string()
                } else {
                    folders_map
                        .get(&n.folder_id)
                        .map(|f| f.name.clone())
                        .unwrap_or_else(|| "默认文件夹".to_string())
                };
                n
            })
            .collect();
        notes.sort_by(|a, b| {
            b.sticky_time
                .cmp(&a.sticky_time)
                .then_with(|| b.modify_date.cmp(&a.modify_date))
        });

        Ok((folders, notes))
    }

    pub async fn get_note_detail(&self, sync_id: &str) -> anyhow::Result<CloudNoteView> {
        let path = format!("/mic/note/pc/v3.1/user/full/{sync_id}");
        let data = self
            .micloud_request("GET", HOST_NOTE, &path, &BTreeMap::new())
            .await?;
        let entry = data.get("entry").unwrap_or(&data);
        let id = json_val_to_string(entry.get("id").or(Some(&Value::String(sync_id.to_string()))));
        let tag = json_val_to_string(entry.get("tag"));
        Ok(parse_note_entry(entry, &id, &tag))
    }

    pub async fn create_note(
        &self,
        subject: &str,
        content: &str,
        folder_id: &str,
    ) -> anyhow::Result<CloudNoteView> {
        let now = now_ms();
        let uuid = Uuid::new_v4().to_string();
        let folder_num = folder_id.parse::<i64>().unwrap_or(0);
        let snippet: String = content.chars().take(200).collect();
        let extra_info = json!({
            "title": subject,
            "clientUuid": uuid,
        })
        .to_string();
        let entry = json!({
            "type": "mdNote",
            "subject": subject,
            "content": content,
            "snippet": snippet,
            "folderId": folder_num,
            "createDate": now,
            "modifyDate": now,
            "alertDate": 0,
            "relationType": "",
            "colorId": 0,
            "setting": {
                "stickyTime": 0,
                "totalSize": 0
            },
            "extraInfo": extra_info,
        });
        let mut params = BTreeMap::new();
        params.insert("entry".to_string(), entry.to_string());
        params.insert("ckey".to_string(), Uuid::new_v4().to_string());
        let data = self
            .micloud_request("POST", HOST_NOTE, "/mic/note/pc/v3.1/user/note", &params)
            .await?;
        let srv_entry = data.get("entry").unwrap_or(&data);
        let sync_id = json_val_to_string(srv_entry.get("id"));
        let sync_tag = json_val_to_string(srv_entry.get("tag"));
        Ok(CloudNoteView {
            sync_id,
            sync_tag,
            uuid,
            subject: subject.to_string(),
            content: content.to_string(),
            snippet,
            folder_id: folder_num.to_string(),
            folder_name: String::new(),
            note_type: "mdNote".to_string(),
            create_date: now,
            modify_date: now,
            color_id: 0,
            sticky_time: 0,
            deleted_at: 0,
        })
    }

    pub async fn update_note(
        &self,
        note: &CloudNoteView,
        subject: &str,
        content: &str,
        folder_id: &str,
    ) -> anyhow::Result<CloudNoteView> {
        let now = now_ms();
        let id_num = note
            .sync_id
            .parse::<i64>()
            .context("无效的云笔记 syncId")?;
        let tag_num = note.sync_tag.parse::<i64>().unwrap_or(0);
        let folder_num = folder_id.parse::<i64>().unwrap_or(0);
        let snippet: String = content.chars().take(200).collect();
        let uuid = if note.uuid.is_empty() {
            Uuid::new_v4().to_string()
        } else {
            note.uuid.clone()
        };
        let extra_info = json!({
            "title": subject,
            "clientUuid": uuid,
        })
        .to_string();
        let entry = json!({
            "id": id_num,
            "tag": tag_num,
            "status": 0,
            "type": if note.note_type.is_empty() { "mdNote" } else { &note.note_type },
            "subject": subject,
            "content": content,
            "snippet": snippet,
            "folderId": folder_num,
            "createDate": note.create_date.max(1),
            "modifyDate": now,
            "alertDate": 0,
            "relationType": "",
            "colorId": note.color_id,
            "setting": {
                "stickyTime": note.sticky_time,
                "totalSize": 0
            },
            "extraInfo": extra_info,
        });
        let mut params = BTreeMap::new();
        params.insert("entry".to_string(), entry.to_string());
        params.insert("ckey".to_string(), Uuid::new_v4().to_string());
        let path = format!("/mic/note/pc/v3.1/user/note/{}", note.sync_id);
        let data = self
            .micloud_request("POST", HOST_NOTE, &path, &params)
            .await?;
        let new_tag = json_val_to_string(
            data.get("tag").or_else(|| data.get("conflictEntry").and_then(|c| c.get("tag"))),
        );
        let mut updated = note.clone();
        updated.subject = subject.to_string();
        updated.content = content.to_string();
        updated.snippet = snippet;
        updated.folder_id = folder_num.to_string();
        updated.modify_date = now;
        if !new_tag.is_empty() {
            updated.sync_tag = new_tag;
        }
        Ok(updated)
    }

    pub async fn delete_note_or_folder(&self, sync_id: &str, sync_tag: &str) -> anyhow::Result<()> {
        let mut params = BTreeMap::new();
        params.insert("tag".to_string(), sync_tag.to_string());
        params.insert("ckey".to_string(), Uuid::new_v4().to_string());
        let path = format!("/mic/note/pc/v3.1/user/full/{sync_id}/delete");
        let _ = self
            .micloud_request("POST", HOST_NOTE, &path, &params)
            .await?;
        Ok(())
    }

    pub async fn restore_note(&self, sync_id: &str) -> anyhow::Result<()> {
        let mut params = BTreeMap::new();
        params.insert("ckey".to_string(), Uuid::new_v4().to_string());
        let path = format!("/mic/note/pc/v3.1/user/note/{sync_id}/restore");
        let _ = self
            .micloud_request("POST", HOST_NOTE, &path, &params)
            .await?;
        Ok(())
    }

    pub async fn purge_note_or_folder(&self, sync_id: &str, sync_tag: &str) -> anyhow::Result<()> {
        let mut params = BTreeMap::new();
        params.insert("tag".to_string(), sync_tag.to_string());
        params.insert("ckey".to_string(), Uuid::new_v4().to_string());
        let path = format!("/mic/note/pc/v3.1/user/full/{sync_id}/purge");
        let _ = self
            .micloud_request("POST", HOST_NOTE, &path, &params)
            .await?;
        Ok(())
    }

    pub async fn list_deleted_notes(&self) -> anyhow::Result<Vec<CloudNoteView>> {
        let mut params = BTreeMap::new();
        params.insert("limit".to_string(), "100".to_string());
        let data = self
            .micloud_request("GET", HOST_NOTE, "/mic/note/pc/v3.1/user/full/deleted", &params)
            .await?;
        let mut out = Vec::new();
        if let Some(entries) = data.get("entries").and_then(Value::as_array) {
            for entry in entries {
                let entry_type = entry.get("type").and_then(Value::as_str).unwrap_or("mdNote");
                if entry_type == "folder" {
                    continue;
                }
                let id = json_val_to_string(entry.get("id"));
                let tag = json_val_to_string(entry.get("tag"));
                if id.is_empty() {
                    continue;
                }
                let mut note = parse_note_entry(entry, &id, &tag);
                note.deleted_at = entry
                    .get("deleteTime")
                    .or_else(|| entry.get("modifyDate"))
                    .and_then(Value::as_i64)
                    .unwrap_or_else(now_ms);
                note.folder_name = "最近删除".to_string();
                out.push(note);
            }
        }
        out.sort_by(|a, b| b.deleted_at.cmp(&a.deleted_at));
        Ok(out)
    }

    pub async fn create_note_folder(&self, name: &str) -> anyhow::Result<CloudNoteFolderView> {
        let now = now_ms();
        let entry = json!({
            "type": "folder",
            "status": 0,
            "subject": name,
            "createDate": now,
            "modifyDate": now,
        });
        let mut params = BTreeMap::new();
        params.insert("entry".to_string(), entry.to_string());
        params.insert("ckey".to_string(), Uuid::new_v4().to_string());
        let data = self
            .micloud_request("POST", HOST_NOTE, "/mic/note/pc/v3.1/user/folder", &params)
            .await?;
        let srv = data.get("entry").unwrap_or(&data);
        Ok(CloudNoteFolderView {
            sync_id: json_val_to_string(srv.get("id")),
            sync_tag: json_val_to_string(srv.get("tag")),
            name: name.to_string(),
            modify_date: now,
        })
    }

    pub async fn rename_note_folder(
        &self,
        sync_id: &str,
        sync_tag: &str,
        new_name: &str,
    ) -> anyhow::Result<()> {
        let now = now_ms();
        let id_num = sync_id.parse::<i64>().context("无效的文件夹 ID")?;
        let tag_num = sync_tag.parse::<i64>().unwrap_or(0);
        let entry = json!({
            "id": id_num,
            "tag": tag_num,
            "type": "folder",
            "status": 0,
            "subject": new_name,
            "modifyDate": now,
        });
        let mut params = BTreeMap::new();
        params.insert("entry".to_string(), entry.to_string());
        params.insert("ckey".to_string(), Uuid::new_v4().to_string());
        let path = format!("/mic/note/pc/v3.1/user/folder/{sync_id}");
        let _ = self
            .micloud_request("POST", HOST_NOTE, &path, &params)
            .await?;
        Ok(())
    }

    // ========================================================================
    // 4. 云相册 (`Gallery`: `https://galleryapi.micloud.xiaomi.net/mic/gallery/pc/v3/user`)
    // ========================================================================

    pub async fn list_gallery(
        &self,
        max_pages: usize,
    ) -> anyhow::Result<(Vec<CloudAlbumView>, Vec<CloudMediaView>)> {
        let mut albums_map = BTreeMap::<String, CloudAlbumView>::new();
        let mut medias_map = BTreeMap::<String, CloudMediaView>::new();

        // 系统预置相册
        for (aid, name) in [("1", "相机"), ("2", "截屏"), ("100", "所有视频")] {
            albums_map.insert(
                aid.to_string(),
                CloudAlbumView {
                    album_id: aid.to_string(),
                    tag: "0".to_string(),
                    name: name.to_string(),
                    count: 0,
                    updated_at: 0,
                    is_system: true,
                },
            );
        }

        let mut sync_tag = "0".to_string();
        let mut sync_extra_info = String::new();
        let thumbs_dir = micloud_thumbs_dir();

        for _page in 0..max_pages.max(1) {
            let mut params = BTreeMap::new();
            params.insert("syncTag".to_string(), sync_tag.clone());
            params.insert("limit".to_string(), "100".to_string());
            params.insert("syncExtraInfo".to_string(), sync_extra_info.clone());
            params.insert("returnHiddenData".to_string(), "false".to_string());
            params.insert("returnSystemAlbum".to_string(), "true".to_string());
            params.insert("returnHiddenType".to_string(), "all".to_string());

            let data = self
                .micloud_request("GET", HOST_GALLERY, "/mic/gallery/pc/v3/user/full", &params)
                .await?;
            if let Some(content) = data.get("content").and_then(Value::as_array) {
                for item in content {
                    let id = json_val_to_string(item.get("id"));
                    if id.is_empty() {
                        continue;
                    }
                    let status = item.get("status").and_then(Value::as_str).unwrap_or("custom");
                    let group_id = json_val_to_string(item.get("groupId"));
                    if status == "deleted" || status == "purged" || group_id == "1000" {
                        albums_map.remove(&id);
                        medias_map.remove(&id);
                        continue;
                    }
                    let tag = json_val_to_string(item.get("tag"));
                    let item_type = item.get("type").and_then(Value::as_str).unwrap_or("image");
                    if group_id == "0" || item_type == "group" {
                        let raw_name = item
                            .get("fileName")
                            .or_else(|| item.get("title"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let name = match id.as_str() {
                            "1" => "相机".to_string(),
                            "2" => "截屏".to_string(),
                            "100" => "所有视频".to_string(),
                            _ if !raw_name.is_empty() => raw_name.to_string(),
                            _ => format!("相册 {id}"),
                        };
                        let updated_at = item
                            .get("dateModified")
                            .or_else(|| item.get("sortTime"))
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                        albums_map.insert(
                            id.clone(),
                            CloudAlbumView {
                                album_id: id.clone(),
                                tag,
                                name,
                                count: 0,
                                updated_at,
                                is_system: matches!(id.as_str(), "1" | "2" | "100"),
                            },
                        );
                    } else {
                        let file_name = item
                            .get("fileName")
                            .or_else(|| item.get("title"))
                            .and_then(Value::as_str)
                            .unwrap_or("未命名媒体")
                            .to_string();
                        let media_type = if item_type == "video" {
                            "video".to_string()
                        } else {
                            "image".to_string()
                        };
                        let mime_type = item
                            .get("mimeType")
                            .and_then(Value::as_str)
                            .unwrap_or(if media_type == "video" {
                                "video/mp4"
                            } else {
                                "image/jpeg"
                            })
                            .to_string();
                        let size = item.get("size").and_then(Value::as_u64).unwrap_or(0);
                        let sha1 = item
                            .get("sha1")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let date_taken = item
                            .get("dateTaken")
                            .or_else(|| item.get("sortTime"))
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                        let date_modified = item
                            .get("dateModified")
                            .and_then(Value::as_i64)
                            .unwrap_or(date_taken);
                        let duration = item.get("duration").and_then(Value::as_i64).unwrap_or(0);
                        let small_thumb_url = item
                            .get("thumbnailInfo")
                            .and_then(|t| t.get("data"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let large_thumb_url = item
                            .get("bigThumbnailInfo")
                            .and_then(|t| t.get("data"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let candidate_thumb = thumbs_dir.join(format!("{id}_small.jpg"));
                        let local_thumb_path = candidate_thumb.is_file().then_some(candidate_thumb);

                        medias_map.insert(
                            id.clone(),
                            CloudMediaView {
                                file_id: id,
                                tag,
                                file_name,
                                media_type,
                                mime_type,
                                size,
                                sha1,
                                group_id,
                                album_name: String::new(),
                                date_taken,
                                date_modified,
                                duration,
                                delete_time: 0,
                                small_thumb_url,
                                large_thumb_url,
                                local_thumb_path,
                                local_download_path: None,
                            },
                        );
                    }
                }
            }
            let last_page = data
                .get("lastPage")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let next_tag = json_val_to_string(data.get("syncTag"));
            sync_extra_info = data
                .get("syncExtraInfo")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if last_page || next_tag.is_empty() || next_tag == sync_tag {
                break;
            }
            sync_tag = next_tag;
        }

        // 统计各相册媒体数量并回填相册名
        let mut video_count = 0usize;
        for media in medias_map.values_mut() {
            if media.media_type == "video" {
                video_count += 1;
            }
            if let Some(alb) = albums_map.get_mut(&media.group_id) {
                alb.count += 1;
                media.album_name = alb.name.clone();
            } else {
                media.album_name = "默认相册".to_string();
            }
        }
        if let Some(video_alb) = albums_map.get_mut("100") {
            video_alb.count = video_count;
        }

        let mut albums: Vec<CloudAlbumView> = albums_map.into_values().collect();
        albums.sort_by(|a, b| {
            b.is_system
                .cmp(&a.is_system)
                .then_with(|| b.count.cmp(&a.count))
                .then_with(|| b.updated_at.cmp(&a.updated_at))
        });

        let mut medias: Vec<CloudMediaView> = medias_map.into_values().collect();
        medias.sort_by(|a, b| b.date_taken.cmp(&a.date_taken));

        Ok((albums, medias))
    }

    /// 拉取并缓存前 N 张云相册缩略图到本地磁盘，供 GPUI 直接渲染图片预览
    pub async fn prefetch_media_thumbnails(&self, medias: &mut [CloudMediaView], max_fetch: usize) {
        let Ok(http) = Self::build_http_client(12) else {
            return;
        };
        let thumbs_dir = micloud_thumbs_dir();
        let mut fetched = 0usize;
        for media in medias.iter_mut() {
            if media.local_thumb_path.as_ref().is_some_and(|p| p.is_file()) {
                continue;
            }
            if fetched >= max_fetch {
                break;
            }
            let mut url = if !media.small_thumb_url.is_empty() {
                media.small_thumb_url.clone()
            } else {
                media.large_thumb_url.clone()
            };
            if url.is_empty() {
                if let Ok(fresh) = self.fetch_fresh_thumb_url(&media.file_id).await {
                    url = fresh;
                }
            }
            if url.is_empty() {
                continue;
            }
            if let Ok(resp) = http.get(&url).send().await {
                if resp.status().is_success() {
                    if let Ok(bytes) = resp.bytes().await {
                        if !bytes.is_empty() {
                            let dest = thumbs_dir.join(format!("{}_small.jpg", media.file_id));
                            if fs::write(&dest, &bytes).is_ok() {
                                media.local_thumb_path = Some(dest);
                                fetched += 1;
                            }
                        }
                    }
                }
            }
        }
    }

    pub async fn fetch_fresh_thumb_url(&self, file_id: &str) -> anyhow::Result<String> {
        let mut params = BTreeMap::new();
        params.insert("ids".to_string(), file_id.to_string());
        let data = self
            .micloud_request("GET", HOST_GALLERY, "/mic/gallery/pc/v3/user/galleries", &params)
            .await?;
        let first = data
            .get("galleries")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .context("未找到媒体缩略图信息")?;
        let url = first
            .get("thumbnailInfo")
            .or_else(|| first.get("bigThumbnailInfo"))
            .and_then(|t| t.get("data"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if url.is_empty() {
            bail!("缩略图地址为空");
        }
        Ok(url)
    }

    pub async fn create_album(&self, name: &str) -> anyhow::Result<CloudAlbumView> {
        let payload = json!({
            "content": {
                "fileName": name,
                "type": "group"
            }
        });
        let mut params = BTreeMap::new();
        params.insert("data".to_string(), payload.to_string());
        let data = self
            .micloud_request("POST", HOST_GALLERY, "/mic/gallery/pc/v3/user/full/album", &params)
            .await?;
        let content = data.get("content").unwrap_or(&data);
        Ok(CloudAlbumView {
            album_id: json_val_to_string(content.get("id")),
            tag: json_val_to_string(content.get("tag")),
            name: name.to_string(),
            count: 0,
            updated_at: now_ms(),
            is_system: false,
        })
    }

    pub async fn rename_album(
        &self,
        album_id: &str,
        tag: &str,
        new_name: &str,
    ) -> anyhow::Result<()> {
        let id_num = album_id.parse::<u64>().context("无效的相册 ID")?;
        let tag_num = tag.parse::<u64>().unwrap_or(0);
        let payload = json!({
            "content": {
                "fileName": new_name,
                "type": "group",
                "id": id_num,
                "tag": tag_num,
                "status": "custom"
            }
        });
        let mut params = BTreeMap::new();
        params.insert("albumId".to_string(), album_id.to_string());
        params.insert("data".to_string(), payload.to_string());
        let path = format!("/mic/gallery/pc/v3/user/full/album/{album_id}/rename");
        let _ = self
            .micloud_request("POST", HOST_GALLERY, &path, &params)
            .await?;
        Ok(())
    }

    pub async fn delete_album(&self, album_id: &str, tag: &str) -> anyhow::Result<()> {
        let mut params = BTreeMap::new();
        params.insert("id".to_string(), album_id.to_string());
        params.insert("tag".to_string(), tag.to_string());
        let path = format!("/mic/gallery/pc/v3/user/full/album/{album_id}/delete");
        let _ = self
            .micloud_request("POST", HOST_GALLERY, &path, &params)
            .await?;
        Ok(())
    }

    pub async fn delete_media(&self, file_id: &str, tag: &str) -> anyhow::Result<()> {
        let id_num = file_id.parse::<u64>().context("无效的媒体 fileId")?;
        let tag_num = tag.parse::<u64>().unwrap_or(0);
        let content = json!([{ "id": id_num, "tag": tag_num }]).to_string();
        let mut params = BTreeMap::new();
        params.insert("content".to_string(), content);
        let _ = self
            .micloud_request(
                "POST",
                HOST_GALLERY,
                "/mic/gallery/pc/v3/user/full/image/batchdelete",
                &params,
            )
            .await?;
        Ok(())
    }

    pub async fn recover_media(&self, file_id: &str, tag: &str) -> anyhow::Result<()> {
        let id_num = file_id.parse::<u64>().context("无效的媒体 fileId")?;
        let tag_num = tag.parse::<u64>().unwrap_or(0);
        let content = json!([{ "id": id_num, "tag": tag_num }]).to_string();
        let mut params = BTreeMap::new();
        params.insert("content".to_string(), content);
        let _ = self
            .micloud_request(
                "POST",
                HOST_GALLERY,
                "/mic/gallery/pc/v3/user/full/image/batchrecovery",
                &params,
            )
            .await?;
        Ok(())
    }

    pub async fn purge_media(&self, file_id: &str, tag: &str) -> anyhow::Result<()> {
        let id_num = file_id.parse::<u64>().context("无效的媒体 fileId")?;
        let tag_num = tag.parse::<u64>().unwrap_or(0);
        let content = json!([{ "id": id_num, "tag": tag_num }]).to_string();
        let mut params = BTreeMap::new();
        params.insert("content".to_string(), content);
        let _ = self
            .micloud_request(
                "POST",
                HOST_GALLERY,
                "/mic/gallery/pc/v3/user/full/image/batchpurge",
                &params,
            )
            .await?;
        Ok(())
    }

    pub async fn move_media(&self, file_id: &str, to_album_id: &str) -> anyhow::Result<()> {
        let mut params = BTreeMap::new();
        params.insert("id".to_string(), file_id.to_string());
        params.insert("toAlbumId".to_string(), to_album_id.to_string());
        let path = format!("/mic/gallery/pc/v3/user/full/image/{file_id}/move");
        let _ = self
            .micloud_request("POST", HOST_GALLERY, &path, &params)
            .await?;
        Ok(())
    }

    pub async fn list_deleted_gallery(&self) -> anyhow::Result<Vec<CloudMediaView>> {
        let mut params = BTreeMap::new();
        params.insert("syncTag".to_string(), "0".to_string());
        params.insert("limit".to_string(), "50".to_string());
        let data = self
            .micloud_request(
                "GET",
                HOST_GALLERY,
                "/mic/gallery/pc/v3/user/full/deleted/list",
                &params,
            )
            .await?;
        let thumbs_dir = micloud_thumbs_dir();
        let mut out = Vec::new();
        if let Some(content) = data.get("content").and_then(Value::as_array) {
            for item in content {
                let id = json_val_to_string(item.get("id"));
                let group_id = json_val_to_string(item.get("groupId"));
                if id.is_empty() || group_id == "1000" {
                    continue;
                }
                let tag = json_val_to_string(item.get("tag"));
                let item_type = item.get("type").and_then(Value::as_str).unwrap_or("image");
                if group_id == "0" || item_type == "group" {
                    continue;
                }
                let file_name = item
                    .get("fileName")
                    .or_else(|| item.get("title"))
                    .and_then(Value::as_str)
                    .unwrap_or("已删除媒体")
                    .to_string();
                let media_type = if item_type == "video" {
                    "video".to_string()
                } else {
                    "image".to_string()
                };
                let size = item.get("size").and_then(Value::as_u64).unwrap_or(0);
                let date_taken = item
                    .get("dateTaken")
                    .or_else(|| item.get("sortTime"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let delete_time = item
                    .get("deleteTime")
                    .and_then(Value::as_i64)
                    .filter(|&d| d > 0)
                    .unwrap_or_else(now_ms);
                let small_thumb_url = item
                    .get("thumbnailInfo")
                    .and_then(|t| t.get("data"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let large_thumb_url = item
                    .get("bigThumbnailInfo")
                    .and_then(|t| t.get("data"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let candidate_thumb = thumbs_dir.join(format!("{id}_small.jpg"));
                let local_thumb_path = candidate_thumb.is_file().then_some(candidate_thumb);

                out.push(CloudMediaView {
                    file_id: id,
                    tag,
                    file_name,
                    media_type,
                    mime_type: String::new(),
                    size,
                    sha1: String::new(),
                    group_id,
                    album_name: "最近删除".to_string(),
                    date_taken,
                    date_modified: date_taken,
                    duration: item.get("duration").and_then(Value::as_i64).unwrap_or(0),
                    delete_time,
                    small_thumb_url,
                    large_thumb_url,
                    local_thumb_path,
                    local_download_path: None,
                });
            }
        }
        out.sort_by(|a, b| b.delete_time.cmp(&a.delete_time));
        Ok(out)
    }

    /// KSS 分块下载云相册原图/视频到本地目录 (`fetchDownloadInfo` -> `kss.blocks`)
    pub async fn download_media(
        &self,
        media: &CloudMediaView,
        target_dir: &Path,
    ) -> anyhow::Result<PathBuf> {
        let path = if media.media_type == "video" {
            format!("/mic/gallery/pc/v3/user/full/video/{}/storage", media.file_id)
        } else {
            format!("/mic/gallery/pc/v3/user/full/{}/storage", media.file_id)
        };
        let data = self
            .micloud_request("GET", HOST_GALLERY, &path, &BTreeMap::new())
            .await?;
        let blocks = data
            .get("kss")
            .and_then(|k| k.get("blocks"))
            .and_then(Value::as_array)
            .context("云相册未返回 KSS 下载分块 (kss.blocks)")?;
        if blocks.is_empty() {
            bail!("云相册 KSS 分块列表为空");
        }

        fs::create_dir_all(target_dir).context("创建下载目录失败")?;
        let dest_path = unique_dest_path(target_dir, &media.file_name);
        let http = Self::build_http_client(60)?;
        let mut combined = Vec::with_capacity(media.size as usize);

        for (idx, block) in blocks.iter().enumerate() {
            let block_url = block
                .get("url")
                .and_then(Value::as_str)
                .or_else(|| {
                    block
                        .get("urls")
                        .and_then(Value::as_array)
                        .and_then(|a| a.first())
                        .and_then(Value::as_str)
                })
                .filter(|s| !s.is_empty())
                .with_context(|| format!("KSS 分块 #{idx} 缺少下载 URL"))?;
            let resp = http
                .get(block_url)
                .send()
                .await
                .with_context(|| format!("下载 KSS 分块 #{idx} 失败"))?;
            if !resp.status().is_success() {
                bail!("KSS 分块 #{idx} 返回 HTTP {}", resp.status().as_u16());
            }
            let bytes = resp.bytes().await?;
            if let Some(expected_sha1) = block
                .get("sha1")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let actual_sha1 = hex::encode(Sha1::digest(&bytes));
                if !actual_sha1.eq_ignore_ascii_case(expected_sha1) {
                    bail!(
                        "KSS 分块 #{idx} SHA1 校验失败 (expected={expected_sha1}, actual={actual_sha1})"
                    );
                }
            }
            combined.extend_from_slice(&bytes);
        }

        fs::write(&dest_path, &combined).context("写入下载文件失败")?;
        Ok(dest_path)
    }

    /// KSS 4MB 分块上传本地图片/视频到指定云相册 (`createUploadTask` -> `upload_block_chunk` -> `confirmUploadComplete`)
    pub async fn upload_media(&self, local_path: &Path, group_id: &str) -> anyhow::Result<String> {
        let bytes = fs::read(local_path)
            .with_context(|| format!("读取待上传文件失败: {}", local_path.display()))?;
        if bytes.is_empty() {
            bail!("待上传文件为空");
        }
        let file_name = local_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("upload.jpg")
            .to_string();
        let ext = local_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("jpg")
            .to_ascii_lowercase();
        let (media_type, mime_type) = match ext.as_str() {
            "mp4" => ("video", "video/mp4"),
            "png" => ("image", "image/png"),
            "gif" => ("image", "image/gif"),
            "bmp" => ("image", "image/bmp"),
            "heic" => ("image", "image/heic"),
            "heif" => ("image", "image/heif"),
            _ => ("image", "image/jpeg"),
        };

        let file_sha1 = hex::encode(Sha1::digest(&bytes));
        let mut block_infos = Vec::new();
        for chunk in bytes.chunks(KSS_BLOCK_SIZE) {
            let chunk_sha1 = hex::encode(Sha1::digest(chunk));
            let chunk_md5 = md5_hex_lower(chunk);
            block_infos.push(json!({
                "sha1": chunk_sha1,
                "md5": chunk_md5,
                "size": chunk.len(),
            }));
        }

        let now = now_ms();
        let target_group = if group_id.is_empty() || group_id == "100" {
            "1"
        } else {
            group_id
        };
        let content_meta = json!({
            "dateModified": now,
            "dateTaken": now,
            "description": "",
            "fileName": file_name,
            "groupId": target_group,
            "mimeType": mime_type,
            "sha1": file_sha1,
            "size": bytes.len(),
            "type": media_type,
        });
        let data_json = json!({
            "content": content_meta,
            "block_infos": block_infos,
        })
        .to_string();

        let mut create_params = BTreeMap::new();
        create_params.insert("data".to_string(), data_json.clone());
        create_params.insert("isClientUploadThumbnail".to_string(), "false".to_string());
        if media_type == "image" {
            create_params.insert("withThumbnail".to_string(), "true".to_string());
        }

        let create_endpoint = if media_type == "video" {
            "/mic/gallery/pc/v3/user/full/video"
        } else {
            "/mic/gallery/pc/v3/user/full"
        };
        let create_resp = self
            .micloud_request("POST", HOST_GALLERY, create_endpoint, &create_params)
            .await?;

        let content_obj = create_resp.get("content").unwrap_or(&create_resp);
        let file_id = json_val_to_string(content_obj.get("id"));
        if file_id.is_empty() {
            bail!("创建云相册上传任务未返回 content.id");
        }

        let file_exists = content_obj
            .get("fileExists")
            .or_else(|| create_resp.get("fileExists"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_duplicated = content_obj
            .get("isDuplicated")
            .or_else(|| create_resp.get("isDuplicated"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if file_exists || is_duplicated {
            return Ok(file_id);
        }

        let kss = create_resp
            .get("kss")
            .context("创建上传任务响应缺少 kss 字段")?;
        let node_url = kss
            .get("node_urls")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .context("KSS 响应缺少 node_urls")?;
        let file_meta = kss
            .get("file_meta")
            .and_then(Value::as_str)
            .unwrap_or("");
        let block_metas = kss
            .get("block_metas")
            .and_then(Value::as_array)
            .context("KSS 响应缺少 block_metas")?;

        let http = Self::build_http_client(60)?;
        let mut commit_metas = Vec::with_capacity(block_metas.len());
        let chunks: Vec<&[u8]> = bytes.chunks(KSS_BLOCK_SIZE).collect();

        for (idx, bm) in block_metas.iter().enumerate() {
            let is_existed = bm
                .get("is_existed")
                .and_then(|v| v.as_bool().or_else(|| v.as_i64().map(|n| n != 0)))
                .unwrap_or(false);
            let block_meta_str = bm
                .get("block_meta")
                .and_then(Value::as_str)
                .unwrap_or("");
            if is_existed {
                commit_metas.push(json!({ "commit_meta": block_meta_str }));
                continue;
            }
            let chunk = chunks
                .get(idx)
                .copied()
                .context("KSS 分块索引超出本地文件范围")?;
            let mut upload_url = reqwest::Url::parse(&format!("{node_url}/upload_block_chunk"))
                .context("解析 KSS upload_block_chunk URL 失败")?;
            upload_url
                .query_pairs_mut()
                .append_pair("chunk_pos", "0")
                .append_pair("file_meta", file_meta)
                .append_pair("block_meta", block_meta_str);

            let resp = http
                .post(upload_url)
                .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(chunk.to_vec())
                .send()
                .await
                .with_context(|| format!("上传 KSS 分块 #{idx} 失败"))?;
            if !resp.status().is_success() {
                bail!("KSS upload_block_chunk 返回 HTTP {}", resp.status().as_u16());
            }
            let chunk_json: Value = resp.json().await.context("解析 KSS 分块响应失败")?;
            let commit_meta = chunk_json
                .get("commit_meta")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .context("KSS 分块响应缺少 commit_meta")?;
            commit_metas.push(json!({ "commit_meta": commit_meta }));
        }

        let confirm_data = json!({
            "content": content_meta,
            "block_infos": block_infos,
            "kss": {
                "file_meta": file_meta,
                "commit_metas": commit_metas,
            }
        })
        .to_string();

        let mut confirm_params = BTreeMap::new();
        confirm_params.insert("data".to_string(), confirm_data);
        confirm_params.insert("withThumbnail".to_string(), "true".to_string());
        if media_type == "image" {
            confirm_params.insert("exifProcess".to_string(), "true".to_string());
        }

        let confirm_endpoint = if media_type == "video" {
            format!("/mic/gallery/pc/v3/user/full/video/{file_id}/storage")
        } else {
            format!("/mic/gallery/pc/v3/user/full/{file_id}/storage")
        };
        let _ = self
            .micloud_request("POST", HOST_GALLERY, &confirm_endpoint, &confirm_params)
            .await?;

        Ok(file_id)
    }

    /// 一键同步全量云服务快照（配额 + 查找设备 + 待办 + 云笔记 + 云相册）并写入本地缓存
    pub async fn sync_all_snapshot(&self, prefetch_thumbs: usize) -> anyhow::Result<CloudSnapshot> {
        let (
            quota_res,
            find_res,
            todo_res,
            note_res,
            del_note_res,
            gallery_res,
            del_gallery_res,
        ) = tokio::join!(
            self.fetch_quota(),
            self.list_find_devices(),
            self.list_todos(),
            self.list_notes_and_folders(),
            self.list_deleted_notes(),
            self.list_gallery(5),
            self.list_deleted_gallery(),
        );

        if quota_res.is_err()
            && find_res.is_err()
            && todo_res.is_err()
            && note_res.is_err()
            && gallery_res.is_err()
        {
            if let Err(e) = note_res {
                return Err(e);
            }
        }

        let quota = quota_res.unwrap_or_default();
        let find_devices = find_res.unwrap_or_default();
        let todos = todo_res.unwrap_or_default();
        let (note_folders, notes) = note_res.unwrap_or_default();
        let deleted_notes = del_note_res.unwrap_or_default();
        let (albums, mut medias) = gallery_res.unwrap_or_default();
        let mut deleted_medias = del_gallery_res.unwrap_or_default();

        if prefetch_thumbs > 0 {
            if !medias.is_empty() {
                self.prefetch_media_thumbnails(&mut medias, prefetch_thumbs)
                    .await;
            }
            if !deleted_medias.is_empty() {
                self.prefetch_media_thumbnails(&mut deleted_medias, 8).await;
            }
        }

        let existing_transfers = load_cached_cloud_snapshot(&self.user_id)
            .map(|s| s.transfers)
            .unwrap_or_default();

        let snap = CloudSnapshot {
            user_id: self.user_id.clone(),
            synced_at_ms: now_ms(),
            e2ee_enabled: self.e2ee_enabled.load(std::sync::atomic::Ordering::Relaxed),
            quota,
            find_devices,
            todos,
            note_folders,
            notes,
            albums,
            medias,
            deleted_notes,
            deleted_medias,
            transfers: existing_transfers,
        };
        save_cached_cloud_snapshot(&snap);
        Ok(snap)
    }
}

// ============================================================================
// 内部解析辅助函数
// ============================================================================

fn json_val_to_string(val: Option<&Value>) -> String {
    match val {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn parse_find_device_item(item: &Value) -> Option<CloudFindDeviceView> {
    let fid = json_val_to_string(item.get("fid"));
    let user_id = json_val_to_string(item.get("userId"));
    if fid.is_empty() || user_id.is_empty() {
        return None;
    }
    let device_type = item
        .get("deviceType")
        .and_then(Value::as_str)
        .unwrap_or("phone")
        .to_string();
    let device_category = item
        .get("deviceCategory")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let (model_name, display_name) = parse_find_device_model_info(item);

    let mut online = false;
    let mut best_battery_ts = i64::MIN;
    let mut battery_level = None;
    let mut battery_charging = false;
    let mut best_loc_ts = i64::MIN;
    let mut address = String::new();
    let mut area = String::new();
    let mut latitude = None;
    let mut longitude = None;
    let mut accuracy = None;
    let mut location_update_time = 0i64;
    let mut can_ring = false;
    let mut can_stop_ring = false;
    let mut can_locate = false;
    let mut can_lost_mode = false;
    let mut default_component_id = 0i32;

    if let Some(components) = item.get("componentList").and_then(Value::as_array) {
        for (idx, comp) in components.iter().enumerate() {
            let cid = comp
                .get("componentId")
                .and_then(Value::as_i64)
                .unwrap_or(0) as i32;
            if idx == 0 {
                default_component_id = cid;
            }
            if comp.get("online").and_then(Value::as_bool).unwrap_or(false) {
                online = true;
            }
            if let Some(cmds) = comp.get("supportCmds").and_then(Value::as_array) {
                for cmd in cmds {
                    match cmd.as_i64().unwrap_or(-1) as i32 {
                        FIND_CMD_RING => {
                            can_ring = true;
                            default_component_id = cid;
                        }
                        FIND_CMD_STOP_RING => can_stop_ring = true,
                        FIND_CMD_LOCATE => can_locate = true,
                        FIND_CMD_LOST_MODE => can_lost_mode = true,
                        _ => {}
                    }
                }
            }
            if let Some(bat) = comp.get("batteryInfo") {
                let ts = bat
                    .get("clientUpdateTime")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if let Some(lvl) = bat.get("level").and_then(Value::as_i64) {
                    if ts >= best_battery_ts {
                        best_battery_ts = ts;
                        battery_level = Some(lvl as i32);
                        battery_charging = bat
                            .get("charging")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                    }
                }
            }
            if let Some(locs) = comp.get("locationList").and_then(Value::as_array) {
                for loc in locs {
                    let ts = loc
                        .get("clientUpdateTime")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    if ts >= best_loc_ts {
                        if let Some(gps_arr) =
                            loc.get("gpsInfoTransformed").and_then(Value::as_array)
                        {
                            let chosen = gps_arr
                                .iter()
                                .find(|g| {
                                    g.get("coordinateType").and_then(Value::as_str)
                                        == Some("autonavi")
                                })
                                .or_else(|| gps_arr.first());
                            if let Some(gps) = chosen {
                                best_loc_ts = ts;
                                location_update_time = ts;
                                address = gps
                                    .get("address")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                area = gps
                                    .get("area")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string();
                                latitude = gps.get("latitude").and_then(Value::as_f64);
                                longitude = gps.get("longitude").and_then(Value::as_f64);
                                accuracy = gps.get("accuracy").and_then(Value::as_f64);
                            }
                        }
                    }
                }
            }
        }
    }

    let fallback_name = if !display_name.is_empty() {
        display_name
    } else if !model_name.is_empty() {
        model_name.clone()
    } else {
        format!("小米设备 ({})", &fid[..fid.len().min(8)])
    };

    Some(CloudFindDeviceView {
        fid,
        user_id,
        device_type,
        device_category,
        model_name: if model_name.is_empty() {
            fallback_name.clone()
        } else {
            model_name
        },
        display_name: fallback_name,
        online,
        battery_level,
        battery_charging,
        address,
        area,
        latitude,
        longitude,
        accuracy,
        location_update_time,
        can_ring,
        can_stop_ring,
        can_locate,
        can_lost_mode,
        default_component_id,
    })
}

fn parse_find_device_model_info(item: &Value) -> (String, String) {
    let Some(comp0) = item.get("componentModelInfo").and_then(|m| m.get("0")) else {
        return (String::new(), String::new());
    };
    let Some(model_obj) = comp0.get("modelName") else {
        return (String::new(), String::new());
    };
    let raw_str = model_obj
        .get("zhCN")
        .or_else(|| model_obj.get("defaultName"))
        .and_then(Value::as_str)
        .or_else(|| {
            model_obj
                .as_object()
                .and_then(|o| o.values().next())
                .and_then(Value::as_str)
        })
        .unwrap_or("");
    if raw_str.is_empty() {
        return (String::new(), String::new());
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(raw_str) {
        let m = parsed
            .get("modelName")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let d = parsed
            .get("deviceName")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        return (m, d);
    }
    (raw_str.trim().to_string(), raw_str.trim().to_string())
}

fn parse_todo_record(rec: &Value) -> Option<CloudTodoView> {
    let sync_id = json_val_to_string(rec.get("id"));
    let e_tag = json_val_to_string(rec.get("eTag"));
    if sync_id.is_empty() {
        return None;
    }
    let cj = rec
        .get("contentJson")
        .and_then(|c| c.get("entity").or(Some(c)))?;
    let raw_content = cj
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let plain_text = cj
        .get("plainText")
        .and_then(Value::as_str)
        .unwrap_or(&raw_content)
        .to_string();
    let title = if let Ok(parsed) = serde_json::from_str::<Value>(&raw_content) {
        parsed
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(&plain_text)
            .to_string()
    } else if !plain_text.is_empty() {
        plain_text.clone()
    } else {
        raw_content.clone()
    };

    Some(CloudTodoView {
        sync_id,
        e_tag,
        entity_id: cj.get("id").and_then(Value::as_i64).unwrap_or(1),
        title,
        content: raw_content,
        is_finish: cj.get("isFinish").and_then(Value::as_i64).unwrap_or(0) != 0,
        finish_time: cj.get("markFinishTime").and_then(Value::as_i64).unwrap_or(0),
        remind_time: cj.get("remindTime").and_then(Value::as_i64).unwrap_or(0),
        created_at: cj.get("createTime").and_then(Value::as_i64).unwrap_or(0),
        updated_at: cj
            .get("lastModifiedTime")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        sort_order: cj
            .get("customSortId")
            .and_then(Value::as_i64)
            .unwrap_or(1_048_576),
    })
}

#[allow(clippy::too_many_arguments)]
fn build_todo_record_json(
    content: &str,
    plain_text: &str,
    is_finish: bool,
    finish_time: i64,
    remind_time: i64,
    sort_order: i64,
    created_at: i64,
    updated_at: i64,
    entity_id: i64,
) -> Value {
    json!({
        "type": "entity",
        "contentJson": {
            "listType": 0,
            "content": content,
            "plainText": plain_text,
            "isFinish": if is_finish { 1 } else { 0 },
            "markFinishTime": finish_time,
            "remindType": if remind_time > 0 { 2 } else { 0 },
            "remindRepeatType": 0,
            "remindTime": remind_time,
            "firstRemindTime": remind_time,
            "customSortId": sort_order,
            "createTime": created_at,
            "lastModifiedTime": updated_at,
            "inputType": 0,
            "expireTime": 0,
            "hideType": 0,
            "folderId": 1,
            "colorLabel": 0,
            "source": "pc",
            "localStatus": 0,
            "serverStatus": 0,
            "audioFileField": "",
            "audioFileName": "",
            "audioFileSize": 0,
            "id": entity_id,
            "assets": []
        }
    })
}

fn parse_note_entry(entry: &Value, sync_id: &str, sync_tag: &str) -> CloudNoteView {
    let extra_info = entry
        .get("extraInfo")
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut subject = entry
        .get("subject")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut uuid = String::new();
    if !extra_info.is_empty() {
        if let Ok(extra_json) = serde_json::from_str::<Value>(extra_info) {
            if let Some(t) = extra_json
                .get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                subject = t.to_string();
            }
            if let Some(u) = extra_json
                .get("clientUuid")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                uuid = u.to_string();
            }
        }
    }
    if uuid.is_empty() {
        uuid = format!("note-{sync_id}");
    }
    let content = entry
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let snippet = entry
        .get("snippet")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let display_content = if !content.is_empty() {
        content
    } else {
        snippet.clone()
    };
    let display_snippet = if !snippet.trim().is_empty() {
        snippet
    } else {
        display_content
            .lines()
            .find(|l| !l.trim().is_empty())
            .map(|l| l.trim().chars().take(80).collect())
            .unwrap_or_default()
    };
    let modify_date = entry.get("modifyDate").and_then(Value::as_i64).unwrap_or(0);
    let create_date = entry
        .get("createDate")
        .and_then(Value::as_i64)
        .filter(|&d| d > 0)
        .unwrap_or(modify_date);
    let folder_id = json_val_to_string(entry.get("folderId"));
    let sticky_time = entry
        .get("setting")
        .and_then(|s| s.get("stickyTime"))
        .and_then(Value::as_i64)
        .unwrap_or(0);

    CloudNoteView {
        sync_id: sync_id.to_string(),
        sync_tag: sync_tag.to_string(),
        uuid,
        subject,
        content: display_content,
        snippet: display_snippet,
        folder_id: if folder_id.is_empty() {
            "0".to_string()
        } else {
            folder_id
        },
        folder_name: String::new(),
        note_type: entry
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("mdNote")
            .to_string(),
        create_date,
        modify_date,
        color_id: entry.get("colorId").and_then(Value::as_i64).unwrap_or(0) as i32,
        sticky_time,
        deleted_at: 0,
    }
}

fn unique_dest_path(dir: &Path, file_name: &str) -> PathBuf {
    let candidate = dir.join(file_name);
    if !candidate.exists() {
        return candidate;
    }
    let stem = Path::new(file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let ext = Path::new(file_name)
        .extension()
        .and_then(|s| s.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    for idx in 1..=999 {
        let next = dir.join(format!("{stem} ({idx}){ext}"));
        if !next.exists() {
            return next;
        }
    }
    candidate
}

fn md5_hex_lower(input: &[u8]) -> String {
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

    let (mut a0, mut b0, mut c0, mut d0) = (0x67452301u32, 0xefcdab89u32, 0x98badcfeu32, 0x10325476u32);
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
    hex::encode(digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_micloud_aes_cbc_roundtrip_and_signature() {
        let ssecurity = base64::engine::general_purpose::STANDARD.encode(b"1234567890abcdef");
        let mut raw_params = BTreeMap::new();
        raw_params.insert("syncTag".to_string(), "0".to_string());
        raw_params.insert("limit".to_string(), "50".to_string());
        raw_params.insert("_nonce".to_string(), "plain_nonce".to_string());

        let prepared =
            micloud_prepare_params("GET", "/mic/note/pc/v3.1/user/full", &raw_params, &ssecurity)
                .expect("prepare params");
        assert_eq!(prepared.get("_nonce").map(String::as_str), Some("plain_nonce"));
        let enc_limit = prepared.get("limit").expect("encrypted limit");
        let dec_limit =
            micloud_decrypt_response(enc_limit, &ssecurity).expect("decrypt limit param");
        assert_eq!(dec_limit, "50");
        assert!(prepared.contains_key("signature"));
    }

    #[test]
    fn test_micloud_aes256_cbc_roundtrip() {
        let ssecurity = base64::engine::general_purpose::STANDARD
            .encode(b"0123456789abcdef0123456789abcdef");
        let cipher = micloud_encrypt_param("{\"hello\":\"小米云服务\"}", &ssecurity)
            .expect("encrypt aes256");
        let plain = micloud_decrypt_response(&cipher, &ssecurity).expect("decrypt aes256");
        assert_eq!(plain, "{\"hello\":\"小米云服务\"}");
    }

    #[test]
    fn test_parse_find_device_item_and_todo_and_note() {
        let find_json = json!({
            "fid": "fid-12345",
            "userId": 987654321i64,
            "deviceType": "phone",
            "deviceCategory": "Xiaomi",
            "componentModelInfo": {
                "0": {
                    "modelName": {
                        "zhCN": "{\"modelName\":\"Xiaomi 15 Pro\",\"deviceName\":\"我的小米 15 Pro\"}"
                    }
                }
            },
            "componentList": [
                {
                    "componentId": 0,
                    "online": true,
                    "supportCmds": [6, 7, 34, 32],
                    "batteryInfo": {
                        "level": 86,
                        "charging": true,
                        "clientUpdateTime": 1730000000000i64
                    },
                    "locationList": [
                        {
                            "clientUpdateTime": 1730000005000i64,
                            "gpsInfoTransformed": [
                                {
                                    "coordinateType": "autonavi",
                                    "address": "北京市海淀区小米科技园",
                                    "area": "海淀区",
                                    "latitude": 40.05703,
                                    "longitude": 116.30842,
                                    "accuracy": 12.5
                                }
                            ]
                        }
                    ]
                }
            ]
        });
        let dev = parse_find_device_item(&find_json).expect("parse find device");
        assert_eq!(dev.fid, "fid-12345");
        assert_eq!(dev.user_id, "987654321");
        assert_eq!(dev.model_name, "Xiaomi 15 Pro");
        assert_eq!(dev.display_name, "我的小米 15 Pro");
        assert!(dev.online);
        assert_eq!(dev.battery_level, Some(86));
        assert!(dev.battery_charging);
        assert!(dev.can_ring);
        assert!(dev.can_stop_ring);
        assert!(dev.can_locate);
        assert_eq!(dev.address, "北京市海淀区小米科技园");

        let todo_rec = json!({
            "id": 10001i64,
            "eTag": "etag-99",
            "status": "normal",
            "contentJson": {
                "id": 42,
                "content": "{\"title\":\"买牛奶\",\"subTodoEntities\":[],\"isExpand\":true}",
                "plainText": "买牛奶",
                "isFinish": 0,
                "markFinishTime": 0,
                "remindTime": 0,
                "createTime": 1730000000000i64,
                "lastModifiedTime": 1730000010000i64,
                "customSortId": 2097152
            }
        });
        let todo = parse_todo_record(&todo_rec).expect("parse todo");
        assert_eq!(todo.sync_id, "10001");
        assert_eq!(todo.e_tag, "etag-99");
        assert_eq!(todo.title, "买牛奶");
        assert!(!todo.is_finish);

        let note_json = json!({
            "id": "555666",
            "tag": "777888",
            "type": "mdNote",
            "status": "normal",
            "subject": "旧标题",
            "content": "这是云笔记正文第一行\n第二行",
            "snippet": "这是云笔记正文第一行",
            "folderId": 0,
            "createDate": 1730000000000i64,
            "modifyDate": 1730000020000i64,
            "extraInfo": "{\"title\":\"架构设计笔记\",\"clientUuid\":\"uuid-abc\"}",
            "setting": {
                "stickyTime": 1730000020000i64
            }
        });
        let note = parse_note_entry(&note_json, "555666", "777888");
        assert_eq!(note.subject, "架构设计笔记");
        assert_eq!(note.uuid, "uuid-abc");
        assert_eq!(note.sticky_time, 1730000020000i64);
    }
}
