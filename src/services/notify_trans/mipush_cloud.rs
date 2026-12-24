//! 小米云（`cn.interconnectapi.micloud.xiaomi.net`）+ MiPush（`cn.app.chat.xiaomi.net:5222`）
//! 云端通知中继客户端，用于适配 HyperOS 2 / OS3.1 手机。
//!
//! 在 OS3.1（`com.milink.service 17.2.x`）上，`NotificationHandler` 仍通过局域网 `notifi_trans`
//! 完成控制面握手（`exc_key` / `ack_key` / `sub` / `query`），但将加密后的通知正文
//! （`NotificationTransMessage.MessageContent`）发往小米云
//! （`mic/interconnect/v1/notification/trans/notify`），再经由 MiPush（`channel_id = 143442`）推送。

use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use base64::Engine;
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::Digest;

use super::{AesCrypto, NotificationMessage, NotifyTransService};
use crate::services::micloud::client::{
    aes_cbc_decrypt_pkcs7_with_iv, aes_cbc_encrypt_pkcs7_with_iv, micloud_decrypt_response,
    micloud_encrypt_param, micloud_gen_signature,
};

const MILINK_MIPUSH_APP_ID: &str = "2882303761517186436";
const MILINK_MIPUSH_APP_TOKEN: &str = "5431718646436";
const MILINK_PACKAGE_NAME: &str = "com.milink.service";
const MILINK_APP_VERSION: &str = "17.2.0.1.2601081906";
const MILINK_APP_VERSION_CODE: i32 = 170020001;
const XMSF_MIPUSH_APP_ID: &str = "1000271";
const XMSF_MIPUSH_APP_TOKEN: &str = "420100086271";
const XMSF_PACKAGE_NAME: &str = "com.xiaomi.xmsf";
const XMSF_APP_VERSION_CODE: &str = "60088";
const MIPUSH_SDK_VERSION_NAME: &str = "6_8_8-C";
const MIPUSH_SDK_VERSION_CODE: i32 = 60088;
const MIPUSH_AES_IV: [u8; 16] = [
    100, 23, 84, 114, 72, 0, 4, 97, 73, 97, 2, 52, 84, 102, 18, 32,
];

/// 来自 `com.xiaomi.push.service.c0`（`f21397a[29..157]`）的 1024 位 RSA 模数。
const XMPUSH_RSA_MODULUS: [u8; 128] = [
    0x93, 0xda, 0x8e, 0x1a, 0xb8, 0x4e, 0x10, 0x46, 0xa6, 0x71, 0xe2, 0x24, 0x55, 0xfd, 0xd5, 0x7b,
    0x3d, 0x9e, 0x04, 0xf0, 0x43, 0x13, 0xa6, 0xb7, 0xfb, 0xa7, 0x24, 0x2c, 0xe5, 0x3b, 0x85, 0x48,
    0xb7, 0xd0, 0x31, 0x0d, 0x10, 0x32, 0xe5, 0xae, 0x12, 0xe4, 0x54, 0x00, 0xd7, 0x10, 0x45, 0xd9,
    0x07, 0x52, 0x38, 0x4f, 0xdb, 0x28, 0x55, 0x6b, 0x62, 0x21, 0x7b, 0xde, 0xcf, 0x6f, 0xf5, 0x31,
    0x1c, 0x75, 0xb6, 0x72, 0x86, 0xe3, 0xac, 0x52, 0x16, 0x86, 0x2a, 0xd8, 0xb1, 0x12, 0x8c, 0xd6,
    0x65, 0xba, 0x2c, 0x0b, 0x3e, 0xcf, 0xfd, 0xea, 0xfe, 0x42, 0x5a, 0x8c, 0xb5, 0x9d, 0x22, 0x79,
    0x45, 0x0a, 0xaf, 0xc7, 0x59, 0xe9, 0xdc, 0xc4, 0xaf, 0x43, 0x8e, 0x0a, 0x4f, 0x64, 0x1d, 0x2f,
    0xe8, 0x6e, 0xbe, 0xf9, 0x57, 0x10, 0x83, 0xa5, 0xd5, 0x99, 0x43, 0xec, 0x29, 0x75, 0xdb, 0xf5,
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedMiPushState {
    pub user_id: String,
    pub token: String,
    pub ssecurity: String,
    #[serde(default)]
    pub reg_id: String,
    #[serde(default)]
    pub reg_secret: String,
    #[serde(default)]
    pub resource: String,
    #[serde(default)]
    pub xmsf_v2: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedPeerKeyEntry {
    pub key_b64: String,
    pub encryption_number: i32,
    #[serde(default)]
    pub prev_key_b64: String,
}

#[derive(Debug, Clone)]
struct MiCloudAuth {
    pub c_user_id: String,
    pub service_token: String,
    pub ssecurity: String,
}

mod state;
mod wire;
pub(crate) use state::{
    CloudAccountCredential, CloudCredentialProvider, MiPushCloud, activate_account_session,
    clear_account_session, clear_subscribed_cloud_peers, deactivate_account_session,
    ensure_mipush_cloud_subscriber, load_persisted_peer_key_with_number, load_persisted_peer_keys,
    persist_peer_encryption_key,
};
use state::{
    is_cloud_relay_enabled, is_current_session, load_mipush_state, load_session_credential,
    save_mipush_state,
};

/// 周期检查本地待订阅设备集合的轻量间隔（纯内存与本地状态比对，不发起网络或钥匙串访问）。
const SUB_CHECK_INTERVAL: Duration = Duration::from_secs(6);
/// 云端订阅失败后的指数退避阶梯（秒），避免异常时高频重试小米云接口。
const SUB_RETRY_BACKOFF_SECS: [u64; 5] = [15, 30, 60, 120, 300];

/// 云端通知订阅失败退避状态机：对同一批失败设备指数退避，发现新设备时立即尝试。
#[derive(Default)]
struct CloudSubscribeBackoff {
    consecutive_failures: u32,
    next_retry_at: Option<Instant>,
    failed_peers: HashSet<String>,
}

impl CloudSubscribeBackoff {
    fn should_attempt(&self, now: Instant, unsynced: &[String]) -> bool {
        if unsynced.is_empty() {
            return false;
        }
        if unsynced.iter().any(|peer| !self.failed_peers.contains(peer)) {
            return true;
        }
        self.next_retry_at.is_none_or(|due| now >= due)
    }

    fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.next_retry_at = None;
        self.failed_peers.clear();
    }

    fn record_failure(&mut self, now: Instant, remaining: Vec<String>) -> Duration {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let idx = (self.consecutive_failures as usize)
            .saturating_sub(1)
            .min(SUB_RETRY_BACKOFF_SECS.len() - 1);
        let delay = Duration::from_secs(SUB_RETRY_BACKOFF_SECS[idx]);
        self.next_retry_at = Some(now + delay);
        self.failed_peers = remaining.into_iter().collect();
        delay
    }
}
use wire::{rsa1024_encrypt_pkcs1v15, rc4_crypt, pb_field_varint, pb_field_str, pb_parse, th_bool, th_i16, th_i32, th_i64, th_bytes, th_str, th_struct, th_parse_struct, decompress_push_payload, build_slim_frame, read_slim_frame, ThVal, T_STOP};

fn register_mipush_account_http(
    cloud: &MiPushCloud,
    data_dir: &Path,
    short_hex: &str,
    generation: u64,
) -> anyhow::Result<PersistedMiPushState> {
    if let Some(existing) = load_mipush_state(data_dir) {
        return Ok(existing);
    }
    let devid_hash = hex::encode(Sha1::digest(format!("{short_hex}_xmsf_pc").as_bytes()));
    let payload = serde_json::json!({
        "appid": XMSF_MIPUSH_APP_ID,
        "apptoken": XMSF_MIPUSH_APP_TOKEN,
        "appversion": XMSF_APP_VERSION_CODE,
        "board": "fuxi",
        "brand": "Xiaomi",
        "devid": format!("g-{devid_hash}"),
        "model": "Xiaomi 13",
        "oaid_type": "0",
        "os": "15-OS2.0.100.0",
        "packagename": XMSF_PACKAGE_NAME,
        "ram": "12.0GB",
        "rom": "256.0GB",
        "sdkversion": MIPUSH_SDK_VERSION_CODE.to_string(),
        "space_id": "0",
    });
    let raw_json = serde_json::to_vec(&payload)?;
    let request_data = rsa1024_encrypt_pkcs1v15(&raw_json);

    let resp_json: serde_json::Value = crate::host::async_rt::block_on(async move {
        let client = crate::tls::client_builder()
            .timeout(Duration::from_secs(12))
            .build()?;
        let body = format!(
            "requestData={}&keyPairVer=1",
            urlencoding::encode(&request_data)
        );
        let resp = client
            .post("https://cn.register.xmpush.xiaomi.com/pass/v2/register/encrypt")
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(body)
            .send()
            .await?;
        let text = resp.text().await?;
        Ok::<serde_json::Value, anyhow::Error>(serde_json::from_str(&text)?)
    })?;

    if resp_json.get("code").and_then(|v| v.as_i64()) != Some(0) {
        bail!("xmpush /pass/v2/register/encrypt failed: {resp_json}");
    }
    let data = resp_json
        .get("data")
        .context("xmpush register response missing data")?;
    let state = PersistedMiPushState {
        user_id: data
            .get("userId")
            .and_then(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .unwrap_or_default(),
        token: data
            .get("token")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        ssecurity: data
            .get("ssecurity")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        reg_id: String::new(),
        reg_secret: String::new(),
        resource: format!("an{:06x}", rand::random::<u32>() & 0xffffff),
        xmsf_v2: true,
    };
    if state.user_id.is_empty() || state.token.is_empty() || state.ssecurity.is_empty() {
        bail!("xmpush register returned incomplete credentials");
    }
    save_mipush_state(cloud, data_dir, &state, generation);
    Ok(state)
}

fn acquire_micloud_auth(cloud: &MiPushCloud, generation: u64) -> anyhow::Result<MiCloudAuth> {
    let stored = load_session_credential(cloud, generation)?;
    let pass_token = stored.pass_token;
    let user_id = stored.user_id;
    let fallback_c_user_id = stored.c_user_id;

    crate::host::async_rt::block_on(async move {
        let client = crate::tls::client_builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()?;
        let resp = client
            .get(
                "https://account.xiaomi.com/pass/serviceLogin?sid=micloud&_json=true&_locale=zh_CN",
            )
            .header(
                reqwest::header::USER_AGENT,
                "Dalvik/2.1.0 (Linux; U; Android 16; 2509FPN0BC Build/BP2A.250605.031.A3)",
            )
            .header(
                reqwest::header::COOKIE,
                format!("passToken={pass_token};userId={user_id}"),
            )
            .send()
            .await?;
        let text = resp.text().await?;
        let trimmed = text
            .trim()
            .strip_prefix("&&&START&&&")
            .unwrap_or(text.trim());
        let sl: serde_json::Value = serde_json::from_str(trimmed)?;
        let ssecurity = sl
            .get("ssecurity")
            .and_then(|v| v.as_str())
            .context("micloud serviceLogin missing ssecurity")?
            .to_string();
        let nonce = sl
            .get("nonce")
            .and_then(|v| {
                v.as_i64()
                    .map(|n| n.to_string())
                    .or_else(|| v.as_str().map(str::to_owned))
            })
            .context("micloud serviceLogin missing nonce")?;
        let location = sl
            .get("location")
            .and_then(|v| v.as_str())
            .context("micloud serviceLogin missing location")?;
        let mut c_user_id = sl
            .get("cUserId")
            .and_then(|v| v.as_str())
            .unwrap_or(&fallback_c_user_id)
            .to_string();

        let sign_input = format!("nonce={nonce}&{ssecurity}");
        let client_sign =
            base64::engine::general_purpose::STANDARD.encode(Sha1::digest(sign_input.as_bytes()));
        let mut sts_url = reqwest::Url::parse(location)?;
        sts_url
            .query_pairs_mut()
            .append_pair("clientSign", &client_sign)
            .append_pair("_userIdNeedEncrypt", "true");

        let mut service_token = String::new();
        let mut cur_url = sts_url;
        for _ in 0..=4 {
            let sts_resp = client
                .get(cur_url.clone())
                .header(
                    reqwest::header::USER_AGENT,
                    "Dalvik/2.1.0 (Linux; U; Android 16; 2509FPN0BC Build/BP2A.250605.031.A3)",
                )
                .send()
                .await?;
            for val in sts_resp.headers().get_all(reqwest::header::SET_COOKIE) {
                if let Ok(raw) = val.to_str() {
                    let pair = raw.split(';').next().unwrap_or("").trim();
                    if let Some((k, v)) = pair.split_once('=') {
                        let k = k.trim();
                        let v = v.trim();
                        if (k == "serviceToken" || k == "micloud_serviceToken") && !v.is_empty() {
                            service_token = v.to_string();
                        } else if k == "cUserId" && !v.is_empty() && c_user_id.is_empty() {
                            c_user_id = v.to_string();
                        }
                    }
                }
            }
            if sts_resp.status().is_redirection() {
                if let Some(loc) = sts_resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                {
                    cur_url = cur_url.join(loc)?;
                    continue;
                }
            }
            break;
        }
        if service_token.is_empty() {
            bail!("failed to obtain micloud serviceToken from STS");
        }
        Ok(MiCloudAuth {
            c_user_id,
            service_token,
            ssecurity,
        })
    })
}

fn micloud_post(
    path: &str,
    params: &BTreeMap<&str, String>,
    auth: &MiCloudAuth,
) -> anyhow::Result<serde_json::Value> {
    let mut enc_map = BTreeMap::<String, String>::new();
    for (k, v) in params {
        let enc = micloud_encrypt_param(v, &auth.ssecurity)?;
        enc_map.insert((*k).to_string(), enc);
    }
    let sig = micloud_gen_signature("POST", &format!("/{path}"), &enc_map, &auth.ssecurity);
    enc_map.insert("signature".to_string(), sig);

    let form_body = enc_map
        .iter()
        .map(|(k, v)| format!("{}={}", urlencoding::encode(k), urlencoding::encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    let url = format!("https://cn.interconnectapi.micloud.xiaomi.net/{path}");
    let cookie = format!(
        "cUserId={}; serviceToken={}",
        auth.c_user_id, auth.service_token
    );

    let raw_resp = crate::host::async_rt::block_on(async move {
        let client = crate::tls::client_builder()
            .timeout(Duration::from_secs(12))
            .build()?;
        let resp = client
            .post(&url)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded; charset=utf-8",
            )
            .header(reqwest::header::COOKIE, cookie)
            .header(reqwest::header::ACCEPT_ENCODING, "application/json")
            .body(form_body)
            .send()
            .await?;
        Ok::<String, anyhow::Error>(resp.text().await?)
    })?;

    let plain = micloud_decrypt_response(&raw_resp, &auth.ssecurity)?;
    Ok(serde_json::from_str(&plain)?)
}

fn collect_target_peers(cloud: &MiPushCloud, data_dir: &Path, local_short_id: &str) -> anyhow::Result<Vec<String>> {
    anyhow::ensure!(cloud.healthy(), "云通知状态锁已毒化");
    let mut peers = crate::host::lock_policy::lock_required(&cloud.pending_peers, "云通知待订阅队列")?
        .clone();
    let uid = crate::host::lock_policy::lock_required(&cloud.account, "云通知账号会话")?
        .user_id
        .clone();
    for id in crate::continuity::discovery::endpoint_cache::list_account_short_ids(
        data_dir,
        uid.as_deref(),
        local_short_id,
    ) {
        peers.insert(id);
    }
    Ok(peers.into_iter().collect())
}

fn register_and_subscribe_on_micloud(
    cloud: &MiPushCloud,
    local_short_id: &str,
    account_did: &str,
    reg_id: &str,
    peers: &[String],
    generation: u64,
) -> anyhow::Result<()> {
    let auth = acquire_micloud_auth(cloud, generation)?;
    anyhow::ensure!(is_current_session(cloud, generation), "云通知账号会话已变化");
    let client_info = serde_json::json!({
        "spType": "0",
        "type": "0",
        "osVersion": "15",
        "appVersion": MILINK_APP_VERSION,
        "os": "xiaomi",
        "region": "China",
    })
    .to_string();

    let mut reg_params = BTreeMap::new();
    reg_params.insert("pushId", reg_id.to_string());
    reg_params.insert("deviceId", account_did.to_string());
    reg_params.insert("hcDid", local_short_id.to_string());
    reg_params.insert("registerDeviceType", "1".to_string());
    reg_params.insert("clientInfoStr", client_info);
    let reg_res = micloud_post("mic/interconnect/v1/push/register", &reg_params, &auth)?;
    tracing::info!(
        ?reg_res,
        "Registered MiPush regId with Xiaomi Cloud interconnect API"
    );
    let apps = NotifyTransService::default_subscription_app_list();
    let app_list = apps
        .iter()
        .filter_map(|app| app.get("packageName").and_then(serde_json::Value::as_str))
        .collect::<Vec<_>>()
        .join(",");

    for peer_id in peers {
        anyhow::ensure!(is_current_session(cloud, generation), "云通知账号会话已变化");
        let mut sub_params = BTreeMap::new();
        sub_params.insert("hcDid", local_short_id.to_string());
        sub_params.insert("targetHcDid", peer_id.clone());
        sub_params.insert("appIdList", app_list.clone());
        match micloud_post(
            "mic/interconnect/v1/notification/trans/subscribe",
            &sub_params,
            &auth,
        ) {
            Ok(sub_res) => {
                tracing::info!(
                    %peer_id,
                    ?sub_res,
                    "Subscribed to phone notifications on Xiaomi Cloud interconnect API"
                );
                if sub_res.get("code").and_then(|v| v.as_i64()) == Some(0) {
                    let session = crate::host::lock_policy::lock_required(&cloud.account, "云通知账号会话")?;
                    if session.generation == generation && session.user_id.is_some() {
                        crate::host::lock_policy::lock_required(&cloud.subscribed_peers, "云通知订阅状态")?
                            .insert(peer_id.clone());
                    }
                }
            }
            Err(err) => {
                tracing::warn!(%peer_id, %err, "Failed to subscribe to phone notifications on Xiaomi Cloud");
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn try_sync_cloud_subscriptions(
    cloud: &MiPushCloud,
    local_short_id: &str,
    account_did: &str,
    reg_id: &str,
    peers: &[String],
    generation: u64,
    backoff: &mut CloudSubscribeBackoff,
) {
    let res = register_and_subscribe_on_micloud(
        cloud,
        local_short_id,
        account_did,
        reg_id,
        peers,
        generation,
    );
    let already = crate::host::lock_policy::lock_required(&cloud.subscribed_peers, "云通知订阅状态")
        .map(|guard| guard.clone())
        .unwrap_or_default();
    let remaining: Vec<String> = peers
        .iter()
        .filter(|p| !already.contains(*p))
        .cloned()
        .collect();
    if let Err(err) = res {
        let retry_in = backoff.record_failure(Instant::now(), remaining);
        tracing::warn!(
            %err,
            retry_after_secs = retry_in.as_secs(),
            "云端通知注册/订阅失败，进入指数退避"
        );
    } else if !remaining.is_empty() {
        let retry_in = backoff.record_failure(Instant::now(), remaining);
        tracing::warn!(
            retry_after_secs = retry_in.as_secs(),
            "部分设备云端通知订阅未完成，进入指数退避"
        );
    } else {
        backoff.record_success();
    }
}

fn build_ack_secmsg(
    user_id: &str,
    resource: &str,
    ssec_raw: &[u8],
    reg_sec_raw: &[u8; 16],
    app_id: &str,
    pkg_name: &str,
    msg_id: &str,
    msg_ts: i64,
    topic: &str,
    seq: u64,
) -> Vec<u8> {
    let mut p5 = Vec::new();
    p5.extend_from_slice(&th_str(3, msg_id));
    p5.extend_from_slice(&th_str(4, app_id));
    p5.extend_from_slice(&th_i64(5, msg_ts));
    if !topic.is_empty() {
        p5.extend_from_slice(&th_str(6, topic));
    }
    p5.extend_from_slice(&th_i16(15, 0));
    p5.push(T_STOP);

    let enc_p5 =
        aes_cbc_encrypt_pkcs7_with_iv(reg_sec_raw, &MIPUSH_AES_IV, &p5).unwrap_or_default();
    let mut n5 = Vec::new();
    n5.extend_from_slice(&th_i64(1, 5));
    n5.extend_from_slice(&th_str(2, user_id));
    n5.extend_from_slice(&th_str(3, "xiaomi.com"));
    n5.extend_from_slice(&th_str(4, resource));
    n5.extend_from_slice(&th_bool(5, false));

    let mut v5 = Vec::new();
    v5.extend_from_slice(&th_i32(1, 6)); // 对应 y4.AckMessage = 6
    v5.extend_from_slice(&th_bool(2, true));
    v5.extend_from_slice(&th_bool(3, true));
    v5.extend_from_slice(&th_bytes(4, &enc_p5));
    v5.extend_from_slice(&th_str(5, app_id));
    v5.extend_from_slice(&th_str(6, pkg_name));
    v5.extend_from_slice(&th_struct(7, &n5));
    v5.push(T_STOP);

    let blob_id = format!("Linux-ack-{seq}");
    let mut key = ssec_raw.to_vec();
    key.push(b'_');
    key.extend_from_slice(blob_id.as_bytes());
    let enc_v5 = rc4_crypt(&key, &v5);

    let mut x1 = Vec::new();
    x1.extend_from_slice(&pb_field_varint(1, 5));
    x1.extend_from_slice(&pb_field_varint(2, user_id.parse::<u64>().unwrap_or(0)));
    x1.extend_from_slice(&pb_field_str(3, "xiaomi.com"));
    x1.extend_from_slice(&pb_field_str(4, resource));
    x1.extend_from_slice(&pb_field_str(5, "SECMSG"));
    x1.extend_from_slice(&pb_field_str(6, "message"));
    x1.extend_from_slice(&pb_field_str(7, &blob_id));
    x1.extend_from_slice(&pb_field_varint(8, 1));
    x1.extend_from_slice(&pb_field_varint(9, 1));
    build_slim_frame(&x1, &enc_v5, None, 1)
}

fn run_single_mipush_session(cloud: &MiPushCloud, data_dir: &Path, generation: u64) -> anyhow::Result<()> {
    let paths = crate::continuity::identity::bootstrap::BootstrapPaths::for_data_dir(data_dir);
    let profile = crate::continuity::identity::profile::LinuxDeviceProfile::load_or_create(
        &paths.profile,
        &crate::host::device_descriptor::hardware_identity_strings().into(),
    )?;
    let local_short_id = profile.device_id_short_hex();
    let identity =
        crate::continuity::identity::cert_enrol::DeviceIdentity::load(&paths.identity).ok();
    let account_did_raw = identity
        .map(|i| i.did)
        .unwrap_or_else(|| profile.did().to_string());
    let account_did = base64::engine::general_purpose::STANDARD_NO_PAD
        .encode(Sha1::digest(account_did_raw.as_bytes()));

    let mut acct = register_mipush_account_http(cloud, data_dir, &local_short_id, generation)?;
    anyhow::ensure!(is_current_session(cloud, generation), "云通知账号会话已变化");
    let ssec_raw = base64::engine::general_purpose::STANDARD
        .decode(&acct.ssecurity)
        .context("decode mipush ssecurity")?;

    let addr = ("cn.app.chat.xiaomi.net", 5222)
        .to_socket_addrs()?
        .next()
        .context("resolve cn.app.chat.xiaomi.net:5222")?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(10))?;
    {
        let mut session = crate::host::lock_policy::lock_required(&cloud.account, "云通知账号会话")?;
        anyhow::ensure!(
            session.generation == generation && session.user_id.is_some(),
            "云通知账号会话已变化"
        );
        session.stream = Some(stream.try_clone()?);
    }
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(12)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    let conn_sid = format!("lx{:06x}", rand::random::<u32>() & 0xffffff);
    let mut b2 = Vec::new();
    b2.extend_from_slice(&pb_field_varint(1, 106));
    b2.extend_from_slice(&pb_field_str(2, "Xiaomi 13"));
    b2.extend_from_slice(&pb_field_str(3, "15"));
    b2.extend_from_slice(&pb_field_str(4, &conn_sid));
    b2.extend_from_slice(&pb_field_varint(5, 48));
    b2.extend_from_slice(&pb_field_str(6, "cn.app.chat.xiaomi.net"));
    b2.extend_from_slice(&pb_field_str(7, ""));
    b2.extend_from_slice(&pb_field_str(8, "zh_CN"));
    b2.extend_from_slice(&pb_field_varint(10, 35));

    let mut x1_conn = Vec::new();
    x1_conn.extend_from_slice(&pb_field_varint(1, 0));
    x1_conn.extend_from_slice(&pb_field_str(3, "xiaomi.com"));
    x1_conn.extend_from_slice(&pb_field_str(5, "CONN"));
    x1_conn.extend_from_slice(&pb_field_str(7, "Linux-0"));
    x1_conn.extend_from_slice(&pb_field_varint(8, 1));
    x1_conn.extend_from_slice(&pb_field_varint(9, 0));

    stream.write_all(&build_slim_frame(&x1_conn, &b2, None, 2))?;
    stream.flush()?;

    let (_btype, _h_pb, conn_reply_bytes) = read_slim_frame(&mut stream, None)?;
    let c2 = pb_parse(&conn_reply_bytes)?;
    let challenge = c2
        .get_str(1)
        .filter(|s| !s.is_empty())
        .context("Slim CONN reply missing challenge")?;

    let mut half_concat = String::new();
    half_concat.push_str(&challenge[challenge.len() / 2..]);
    half_concat.push_str(&conn_sid[conn_sid.len() / 2..]);
    let session_key = rc4_crypt(challenge.as_bytes(), half_concat.as_bytes());

    let resource = if acct.resource.is_empty() {
        let r = format!("an{:06x}", rand::random::<u32>() & 0xffffff);
        acct.resource = r.clone();
        save_mipush_state(cloud, data_dir, &acct, generation);
        r
    } else {
        acct.resource.clone()
    };
    let from_jid = format!("{}@xiaomi.com/{resource}", acct.user_id);
    let bind_id = "Linux-1";
    let client_attrs = "sdk_ver:48,cpvn:6_8_8-C,cpvc:60088,country_code:CN,region:China,miui_vn:V816,miui_vc:816,android_ver:35,n_belong_to_app:true";
    let cloud_attrs = format!("appid:{XMSF_MIPUSH_APP_ID},locale:zh_CN,sync:1");

    let mut bind_map = BTreeMap::new();
    bind_map.insert("challenge", challenge.as_str());
    bind_map.insert("chid", "5");
    bind_map.insert("client_attrs", client_attrs);
    bind_map.insert("cloud_attrs", cloud_attrs.as_str());
    bind_map.insert("from", from_jid.as_str());
    bind_map.insert("id", bind_id);
    bind_map.insert("kick", "0");
    bind_map.insert("to", "xiaomi.com");
    bind_map.insert("token", acct.token.as_str());

    let mut sig_parts = Vec::with_capacity(bind_map.len() + 2);
    sig_parts.push("XMPUSH-PASS".to_string());
    for (k, v) in &bind_map {
        sig_parts.push(format!("{k}={v}"));
    }
    sig_parts.push(acct.ssecurity.clone());
    let bind_sig = base64::engine::general_purpose::STANDARD
        .encode(Sha1::digest(sig_parts.join("&").as_bytes()));

    let mut z1 = Vec::new();
    z1.extend_from_slice(&pb_field_str(1, &acct.token));
    z1.extend_from_slice(&pb_field_str(2, "0"));
    z1.extend_from_slice(&pb_field_str(3, "XMPUSH-PASS"));
    z1.extend_from_slice(&pb_field_str(4, client_attrs));
    z1.extend_from_slice(&pb_field_str(5, &cloud_attrs));
    z1.extend_from_slice(&pb_field_str(6, &bind_sig));

    let mut x1_bind = Vec::new();
    x1_bind.extend_from_slice(&pb_field_varint(1, 5));
    x1_bind.extend_from_slice(&pb_field_varint(
        2,
        acct.user_id.parse::<u64>().unwrap_or(0),
    ));
    x1_bind.extend_from_slice(&pb_field_str(3, "xiaomi.com"));
    x1_bind.extend_from_slice(&pb_field_str(4, &resource));
    x1_bind.extend_from_slice(&pb_field_str(5, "BIND"));
    x1_bind.extend_from_slice(&pb_field_str(7, bind_id));
    x1_bind.extend_from_slice(&pb_field_varint(8, 1));
    x1_bind.extend_from_slice(&pb_field_varint(9, 0));

    stream.write_all(&build_slim_frame(&x1_bind, &z1, Some(&session_key), 2))?;
    stream.flush()?;

    let (_btype, bind_h, bind_p) = read_slim_frame(&mut stream, Some(&session_key))?;
    if bind_h.get_str(5).as_deref() == Some("BIND") {
        let a2 = pb_parse(&bind_p)?;
        if a2.varints.get(&1).copied() != Some(1) {
            bail!("Slim BIND rejected: {:?}", a2.get_str(4));
        }
        tracing::info!("MiPush Slim XMPP channel bound (chid=5)");
    }

    if acct.reg_id.is_empty() || acct.reg_secret.is_empty() {
        let mut z5 = Vec::new();
        z5.extend_from_slice(&th_str(3, "Reg-1"));
        z5.extend_from_slice(&th_str(4, MILINK_MIPUSH_APP_ID));
        z5.extend_from_slice(&th_str(5, MILINK_APP_VERSION));
        z5.extend_from_slice(&th_str(6, MILINK_PACKAGE_NAME));
        z5.extend_from_slice(&th_str(7, MILINK_MIPUSH_APP_TOKEN));
        z5.extend_from_slice(&th_str(8, &local_short_id.to_ascii_lowercase()));
        z5.extend_from_slice(&th_str(12, MIPUSH_SDK_VERSION_NAME));
        z5.extend_from_slice(&th_i32(13, MIPUSH_SDK_VERSION_CODE));
        z5.extend_from_slice(&th_i32(14, MILINK_APP_VERSION_CODE));
        z5.extend_from_slice(&th_i32(20, 0));
        z5.push(T_STOP);

        let mut n5 = Vec::new();
        n5.extend_from_slice(&th_i64(1, 5));
        n5.extend_from_slice(&th_str(2, &acct.user_id));
        n5.extend_from_slice(&th_str(3, "xiaomi.com"));
        n5.extend_from_slice(&th_str(4, &resource));
        n5.extend_from_slice(&th_bool(5, false));

        let mut v5 = Vec::new();
        v5.extend_from_slice(&th_i32(1, 1)); // 对应 Registration = 1
        v5.extend_from_slice(&th_bool(2, false));
        v5.extend_from_slice(&th_bool(3, true));
        v5.extend_from_slice(&th_bytes(4, &z5));
        v5.extend_from_slice(&th_str(5, MILINK_MIPUSH_APP_ID));
        v5.extend_from_slice(&th_str(6, MILINK_PACKAGE_NAME));
        v5.extend_from_slice(&th_struct(7, &n5));
        v5.push(T_STOP);

        let sec_id = "Linux-2";
        let mut bkey = ssec_raw.clone();
        bkey.push(b'_');
        bkey.extend_from_slice(sec_id.as_bytes());
        let enc_v5 = rc4_crypt(&bkey, &v5);

        let mut x1_sec = Vec::new();
        x1_sec.extend_from_slice(&pb_field_varint(1, 5));
        x1_sec.extend_from_slice(&pb_field_varint(
            2,
            acct.user_id.parse::<u64>().unwrap_or(0),
        ));
        x1_sec.extend_from_slice(&pb_field_str(3, "xiaomi.com"));
        x1_sec.extend_from_slice(&pb_field_str(4, &resource));
        x1_sec.extend_from_slice(&pb_field_str(5, "SECMSG"));
        x1_sec.extend_from_slice(&pb_field_str(6, "message"));
        x1_sec.extend_from_slice(&pb_field_str(7, sec_id));
        x1_sec.extend_from_slice(&pb_field_varint(8, 1));
        x1_sec.extend_from_slice(&pb_field_varint(9, 1));

        stream.write_all(&build_slim_frame(&x1_sec, &enc_v5, Some(&session_key), 1))?;
        stream.flush()?;
    }

    let mut sub_backoff = CloudSubscribeBackoff::default();
    if !acct.reg_id.is_empty() {
        let peers = collect_target_peers(cloud, data_dir, &local_short_id)?;
        if !peers.is_empty() {
            try_sync_cloud_subscriptions(
                cloud,
                &local_short_id,
                &account_did,
                &acct.reg_id,
                &peers,
                generation,
                &mut sub_backoff,
            );
        }
    }

    let mut ping_seq = 10u64;
    let mut ack_seq = 1u64;
    let mut x1_ping = Vec::new();
    x1_ping.extend_from_slice(&pb_field_varint(1, 0));
    x1_ping.extend_from_slice(&pb_field_str(5, "PING"));
    x1_ping.extend_from_slice(&pb_field_str(7, &format!("ping-{ping_seq}")));
    let _ = stream.write_all(&build_slim_frame(&x1_ping, &[], Some(&session_key), 2));
    let _ = stream.flush();
    let mut last_sub_check = Instant::now();

    loop {
        if !is_current_session(cloud, generation) || !is_cloud_relay_enabled(cloud) {
            tracing::info!(
                "MiPush cloud notification session paused because notification relay is disabled"
            );
            return Ok(());
        }
        if !acct.reg_id.is_empty() && last_sub_check.elapsed() >= SUB_CHECK_INTERVAL {
            let now = Instant::now();
            last_sub_check = now;
            let all_peers = collect_target_peers(cloud, data_dir, &local_short_id)?;
            let already = crate::host::lock_policy::lock_required(&cloud.subscribed_peers, "云通知订阅状态")?
                .clone();
            let unsynced: Vec<String> = all_peers
                .into_iter()
                .filter(|p| !already.contains(p))
                .collect();
            if sub_backoff.should_attempt(now, &unsynced) {
                try_sync_cloud_subscriptions(
                    cloud,
                    &local_short_id,
                    &account_did,
                    &acct.reg_id,
                    &unsynced,
                    generation,
                    &mut sub_backoff,
                );
            }
        }

        match read_slim_frame(&mut stream, Some(&session_key)) {
            Ok((_btype, h_pb, p_bytes)) => {
                if !is_current_session(cloud, generation) {
                    return Ok(());
                }
                let cmd = h_pb.get_str(5).unwrap_or_default();
                let bid = h_pb.get_str(7).unwrap_or_default();
                let cipher = h_pb.varints.get(&9).copied().unwrap_or(0);

                tracing::info!(%cmd, %bid, cipher, len = p_bytes.len(), varints = ?h_pb.varints, bytes = ?h_pb.bytes, "Received Slim frame");
                if cmd == "PING" {
                    tracing::debug!(id = %bid, "Received Slim PING from server");
                } else if cmd == "CLOSE" || cmd == "KICK" {
                    bail!("Server sent Slim {cmd}: bid={bid}");
                } else if cmd == "SECMSG" {
                    let dec_p = if cipher == 1 {
                        let mut bkey = ssec_raw.clone();
                        bkey.push(b'_');
                        bkey.extend_from_slice(bid.as_bytes());
                        rc4_crypt(&bkey, &p_bytes)
                    } else {
                        p_bytes
                    };
                    let raw_v5 = decompress_push_payload(&dec_p);
                    let Ok((v5_in, _)) = th_parse_struct(&raw_v5, 0) else {
                        continue;
                    };
                    let action = v5_in.get(&1).and_then(ThVal::as_i32).unwrap_or(0);
                    let enc_act = v5_in.get(&2).and_then(ThVal::as_bool).unwrap_or(false);
                    let Some(push_bytes) = v5_in.get(&4).and_then(ThVal::as_bytes) else {
                        continue;
                    };

                    tracing::info!(
                        action,
                        enc_act,
                        payload_len = push_bytes.len(),
                        "Processing SECMSG push"
                    );
                    if action == 1 {
                        // RegistrationResult（a6 结构）
                        let plain_act = if enc_act {
                            let Ok(skey): Result<[u8; 16], _> = ssec_raw.as_slice().try_into()
                            else {
                                continue;
                            };
                            let Ok(p) =
                                aes_cbc_decrypt_pkcs7_with_iv(&skey, &MIPUSH_AES_IV, push_bytes)
                            else {
                                continue;
                            };
                            p
                        } else {
                            push_bytes.to_vec()
                        };
                        if let Ok((a6, _)) = th_parse_struct(&plain_act, 0) {
                            let err_code = a6.get(&6).and_then(ThVal::as_i64).unwrap_or(-1);
                            let reg_id = a6.get(&8).and_then(ThVal::as_str).unwrap_or_default();
                            let reg_secret = a6.get(&9).and_then(ThVal::as_str).unwrap_or_default();
                            if err_code == 0 && !reg_id.is_empty() && !reg_secret.is_empty() {
                                acct.reg_id = reg_id;
                                acct.reg_secret = reg_secret;
                                save_mipush_state(cloud, data_dir, &acct, generation);
                                tracing::info!(
                                    "MiPush Registration succeeded; syncing with Xiaomi Cloud"
                                );
                                sub_backoff.record_success();
                                let peers = collect_target_peers(cloud, data_dir, &local_short_id)?;
                                if !peers.is_empty() {
                                    try_sync_cloud_subscriptions(
                                        cloud,
                                        &local_short_id,
                                        &account_did,
                                        &acct.reg_id,
                                        &peers,
                                        generation,
                                        &mut sub_backoff,
                                    );
                                }
                            }
                        }
                    } else if action == 5 || action == 9 {
                        // SendMessage（5）或 Notification（9）
                        let Ok(reg_sec_vec) =
                            base64::engine::general_purpose::STANDARD.decode(&acct.reg_secret)
                        else {
                            continue;
                        };
                        let Ok(reg_sec_key): Result<[u8; 16], _> =
                            reg_sec_vec.as_slice().try_into()
                        else {
                            continue;
                        };
                        let plain_act = if enc_act {
                            let Ok(p) = aes_cbc_decrypt_pkcs7_with_iv(
                                &reg_sec_key,
                                &MIPUSH_AES_IV,
                                push_bytes,
                            ) else {
                                continue;
                            };
                            p
                        } else {
                            push_bytes.to_vec()
                        };
                        let Ok((inner, _)) = th_parse_struct(&plain_act, 0) else {
                            continue;
                        };
                        // 从 v5 字段 8 提取 metaInfo 以构造 AckMessage 确认包
                        if let Some(meta) = v5_in.get(&8).and_then(ThVal::as_struct) {
                            let meta_id = meta.get(&1).and_then(ThVal::as_str).unwrap_or(bid);
                            let meta_ts = meta.get(&2).and_then(ThVal::as_i64).unwrap_or(0);
                            let meta_topic =
                                meta.get(&3).and_then(ThVal::as_str).unwrap_or_default();
                            ack_seq += 1;
                            let mut ack_pkt = build_ack_secmsg(
                                &acct.user_id,
                                &resource,
                                &ssec_raw,
                                &reg_sec_key,
                                MILINK_MIPUSH_APP_ID,
                                MILINK_PACKAGE_NAME,
                                &meta_id,
                                meta_ts,
                                &meta_topic,
                                ack_seq,
                            );
                            // 使用 session_key 重新封装外层 Slim 帧
                            let hlen = u16::from_be_bytes([ack_pkt[10], ack_pkt[11]]) as usize;
                            let plen = u32::from_be_bytes([
                                ack_pkt[12],
                                ack_pkt[13],
                                ack_pkt[14],
                                ack_pkt[15],
                            ]) as usize;
                            let h_slice = ack_pkt[16..16 + hlen].to_vec();
                            let p_slice = ack_pkt[16 + hlen..16 + hlen + plen].to_vec();
                            ack_pkt = build_slim_frame(&h_slice, &p_slice, Some(&session_key), 1);
                            let _ = stream.write_all(&ack_pkt);
                            let _ = stream.flush();
                        }

                        if let Some(k5) = inner.get(&8).and_then(ThVal::as_struct) {
                            if let Some(payload_str) = k5.get(&4).and_then(ThVal::as_str) {
                                tracing::info!(
                                    len = payload_str.len(),
                                    "Received cloud notification payload over MiPush"
                                );
                                let _delivery = crate::host::lock_policy::lock_required(&cloud.delivery_gate, "云通知投递门禁")?;
                                if is_current_session(cloud, generation) {
                                    let service = crate::host::lock_policy::lock_required(&cloud.account, "云通知账号会话")?.service.upgrade();
                                    if let Some(service) = service {
                                        service.deliver_cloud_notification(&payload_str);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Err(err) => {
                let is_timeout = err.downcast_ref::<std::io::Error>().is_some_and(|e| {
                    matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    )
                }) || err.to_string().contains("timed out")
                    || err.to_string().contains("WouldBlock");
                if is_timeout {
                    if !is_current_session(cloud, generation) || !is_cloud_relay_enabled(cloud) {
                        return Ok(());
                    }
                    ping_seq += 1;
                    let mut x1_ping = Vec::new();
                    x1_ping.extend_from_slice(&pb_field_varint(1, 0));
                    x1_ping.extend_from_slice(&pb_field_str(5, "PING"));
                    x1_ping.extend_from_slice(&pb_field_str(7, &format!("ping-{ping_seq}")));
                    stream.write_all(&build_slim_frame(&x1_ping, &[], Some(&session_key), 2))?;
                    stream.flush()?;
                    continue;
                }
                return Err(err);
            }
        }
    }
}

fn mipush_cloud_worker_loop(cloud: Arc<MiPushCloud>) {
    loop {
        if !is_cloud_relay_enabled(&cloud) {
            let Ok(mut started) = crate::host::lock_policy::lock_required(&cloud.worker_started, "云通知工作者租约") else { return; };
            // 与并发订阅启动串行，退出前重查，避免刚恢复的账号遗漏工作者。
            if !is_cloud_relay_enabled(&cloud) {
                *started = false;
                return;
            }
        }
        let context = {
            let Ok(session) = crate::host::lock_policy::lock_required(&cloud.account, "云通知账号会话") else { return; };
            session
                .data_dir
                .clone()
                .filter(|_| session.user_id.is_some())
                .map(|dir| (dir, session.generation))
        };
        let Some((data_dir, generation)) = context else {
            continue;
        };
        if let Err(err) = run_single_mipush_session(&cloud, &data_dir, generation) {
            tracing::warn!(%err, "MiPush cloud notification session ended; reconnecting in 5s");
        }
        {
            let Ok(mut session) = crate::host::lock_policy::lock_required(&cloud.account, "云通知账号会话") else { return; };
            if session.generation == generation {
                session.stream = None;
            }
        }
        // 仅活动账号需要重连退避；账号关闭后下一轮直接退出。
        if is_cloud_relay_enabled(&cloud) { std::thread::sleep(Duration::from_secs(5)); }
    }
}

impl NotifyTransService {
    /// 解密并投递经由小米云 / MiPush 通道（`channel_id = "143442"`）收到的
    /// `NotificationTransMessage.MessageContent` JSON 载荷。
    pub fn deliver_cloud_notification(&self, payload_json: &str) {
        if !self.is_relay_enabled() {
            return;
        }
        let Ok(outer) = serde_json::from_str::<serde_json::Value>(payload_json) else {
            tracing::warn!("MiPush notification payload is not valid JSON");
            return;
        };
        let Some(plain_msg) = outer.get("plainMessage") else {
            return;
        };
        let Some(enc_b64) = outer.get("encryptedMessage").and_then(|v| v.as_str()) else {
            return;
        };
        let sender_id = plain_msg
            .get("senderDeviceId")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .trim()
            .to_ascii_uppercase();
        let device_name = plain_msg
            .get("deviceName")
            .and_then(|v| v.as_str())
            .unwrap_or(&sender_id)
            .to_string();
        let enc_number = plain_msg
            .get("encryptionNumber")
            .and_then(|v| v.as_i64())
            .map(|n| n as i32);

        let Ok(cipher_bytes) = base64::engine::general_purpose::STANDARD.decode(enc_b64.trim())
        else {
            tracing::warn!("MiPush encryptedMessage is not valid Base64");
            return;
        };

        let candidates = self.candidate_keys(&sender_id, enc_number);
        let mut decrypted_msg: Option<NotificationMessage> = None;
        for key in candidates {
            if let Ok(pt) = AesCrypto::aes_gcm_decrypt(&cipher_bytes, &key) {
                if let Ok(mut msg) = serde_json::from_slice::<NotificationMessage>(&pt) {
                    if msg.device_name.trim().is_empty() {
                        msg.device_name = device_name.clone();
                    }
                    if msg.sender_device_id.trim().is_empty() {
                        msg.sender_device_id = sender_id.clone();
                    }
                    decrypted_msg = Some(msg);
                    break;
                }
            }
        }

        let Some(message) = decrypted_msg else {
            tracing::warn!(
                %sender_id,
                ?enc_number,
                "Failed to decrypt MiPush cloud notification with any known key"
            );
            return;
        };

        let peer_label = if !sender_id.is_empty() {
            sender_id.as_str()
        } else {
            device_name.as_str()
        };
        self.publish_notification(peer_label, &message);
    }
}

#[cfg(test)]
mod backoff_tests {
    use super::*;

    #[test]
    fn cloud_subscribe_backoff_escalates_caps_and_resets_on_new_peer_or_success() {
        let mut backoff = CloudSubscribeBackoff::default();
        let peer_a = vec!["AABBCCDD".to_string()];
        let t0 = Instant::now();

        assert!(!backoff.should_attempt(t0, &[]));
        assert!(backoff.should_attempt(t0, &peer_a));

        let expected = [15u64, 30, 60, 120, 300, 300];
        let mut now = t0;
        for secs in expected {
            let delay = backoff.record_failure(now, peer_a.clone());
            assert_eq!(delay, Duration::from_secs(secs));
            assert!(!backoff.should_attempt(now + Duration::from_secs(secs - 1), &peer_a));
            assert!(backoff.should_attempt(now + Duration::from_secs(secs), &peer_a));
            now += Duration::from_secs(secs);
        }

        // 发现未记录失败的新设备时，不受旧设备退避窗阻塞。
        let with_new_peer = vec!["AABBCCDD".to_string(), "11223344".to_string()];
        assert!(backoff.should_attempt(now - Duration::from_secs(100), &with_new_peer));

        // 成功后彻底清零退避状态。
        backoff.record_success();
        assert_eq!(
            backoff.record_failure(now, peer_a),
            Duration::from_secs(15)
        );
    }
}
