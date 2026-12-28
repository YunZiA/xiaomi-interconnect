//! 小米云服务 (`MiCloud`) 纯 Rust 原生客户端与四大业务模块：
//! 1. 查找设备 (`i.mi.com/find/v2..v3`)
//! 2. 云待办 (`noteapi.micloud.xiaomi.net/mic/todo/pc/v1/user/records`)
//! 3. 云笔记 (`noteapi.micloud.xiaomi.net/mic/note/pc/v3.1/user` & `fileapi.micloud.xiaomi.net`)
//! 4. 云相册 (`galleryapi.micloud.xiaomi.net/mic/gallery/pc/v3/user` + KSS 4MB 分块上传下载)

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use aes::cipher::{BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use aes::{Aes128, Aes256};
use anyhow::{bail, Context};
use base64::Engine;
use reqwest::header::{CONTENT_TYPE, COOKIE, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use uuid::Uuid;

use super::passport::{
    exchange_pass_token_for_sid_async, invalidate_cached_cloud_sid, PASSPORT_UA,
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

use crate::host::clock::unix_ms_i64 as now_ms;

mod crypto;
pub use crypto::*;
mod models;
pub use models::*;
mod cache;
pub use cache::*;
mod content_access;
mod e2ee;
pub(crate) use content_access::CloudContentAccess;
mod find;
mod gallery;
mod kss;
mod thumbnails;
mod note_images;
mod notes;
mod request;
pub(crate) use request::{cloud_e2ee_notice, cloud_edit_notice};
mod snapshot;
mod todo;

#[derive(Clone)]
pub struct MiCloudAccountClient {
    data_dir: PathBuf,
    cache_gate: Option<super::passport::CacheWriteGate>,
    content_access: std::sync::Arc<CloudContentAccess>,
    content_state: std::sync::Arc<tokio::sync::OnceCell<std::sync::Arc<e2ee::State>>>,
    #[cfg(test)]
    keybag_loopback: Option<std::net::SocketAddr>,
    pub user_id: String,
    pub pass_token: String,
    pub c_user_id: String,
    pub e2ee_enabled: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl MiCloudAccountClient {
    pub fn new(user_id: String, pass_token: String, c_user_id: String, data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            cache_gate: None,
            content_access: Default::default(),
            content_state: Default::default(),
            #[cfg(test)]
            keybag_loopback: None,
            user_id,
            pass_token,
            c_user_id,
            e2ee_enabled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }
    /// 运行时为同一账号代次的所有请求注入共享的写入限制和缓存校验。
    pub(crate) fn with_account_session(
        mut self,
        access: std::sync::Arc<CloudContentAccess>,
        gate: super::passport::CacheWriteGate,
    ) -> Self {
        self.content_access = access;
        self.cache_gate = Some(gate);
        self
    }
}

fn json_val_to_string(val: Option<&Value>) -> String {
    match val {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

#[path = "write_records.rs"]
mod write_records;
use write_records::{
    build_note_update, build_todo_update, checked_write_response, record_with_server_metadata,
};

#[cfg(test)]
use crypto::{decode_micloud_response_json, micloud_prepare_params_with_extra_query};
#[cfg(test)]
use find::parse_find_device_item;
#[cfg(test)]
use notes::parse_note_entry;
#[cfg(test)]
use request::{
    checked_cloud_redirect, classify_cloud_error, signed_get_url, tag_cloud_error,
    tagged_cloud_error, CloudSyncReason,
};
#[cfg(test)]
use snapshot::keep_previous_on_error;
#[cfg(test)]
use todo::{extract_todo_sync_token, parse_todo_record};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirected_get_replaces_previous_signed_parameters() {
        let base = reqwest::Url::parse(
            "https://noteapi.micloud.xiaomi.net/mock?record=old&signature=old&region=cn",
        )
        .unwrap();
        let signed = BTreeMap::from([
            ("record".into(), "new".into()),
            ("signature".into(), "new-signature".into()),
        ]);
        let result = signed_get_url(base.clone(), &signed);
        let pairs: Vec<_> = result.query_pairs().into_owned().collect();
        assert_eq!(pairs.len(), 3);
        assert_eq!(pairs.iter().filter(|(k, _)| k == "signature").count(), 1);
        assert!(pairs.contains(&("signature".into(), "new-signature".into())));
        assert!(pairs.contains(&("region".into(), "cn".into())));
        assert!(checked_cloud_redirect(&base, "https://example.invalid/mock").is_err());
    }

    #[test]
    fn failed_snapshot_module_retains_existing_data() {
        let previous = vec!["mock-note"];
        let mut errors = CloudSyncErrors::default();
        let kept = keep_previous_on_error(
            Err(anyhow::anyhow!("mock failure")),
            previous,
            "笔记",
            4,
            &mut errors,
        );
        assert_eq!(kept, vec!["mock-note"]);
        assert_eq!(errors.modules, vec!["笔记"]);
        assert!(errors.retained_cache);
        assert!(errors.e2ee_modules.is_empty());
        let empty = keep_previous_on_error(Ok(Vec::<&str>::new()), kept, "笔记", 4, &mut errors);
        assert!(empty.is_empty());
    }

    #[test]
    fn hex_length_framed_responses_deframe_and_decrypt_cleanly() {
        let ssecurity = base64::engine::general_purpose::STANDARD.encode(b"1234567890abcdef");
        let payload = json!({
            "code": 0,
            "data": {
                "entries": [{"id": "1001", "subject": "单帧与多帧测试"}],
                "lastPage": true
            }
        })
        .to_string();
        let b64 = micloud_encrypt_param(&payload, &ssecurity).expect("encrypt payload");

        // 1. 单帧十六进制长度分帧（类似 98\r\n<base64>\r\n）
        let single_framed = format!("{:x}\r\n{b64}\r\n", b64.len());
        assert_eq!(deframe_micloud_body(&single_framed), b64);
        let decoded_single =
            decode_micloud_response_json(200, &single_framed, &ssecurity).expect("single frame");
        assert_eq!(decoded_single["code"], 0);
        assert_eq!(
            decoded_single["data"]["entries"][0]["subject"],
            "单帧与多帧测试"
        );

        // 2. 多帧拼接 + 0 终止块（类似 3f37\r\n...\r\n10000\r\n...\r\n0\r\n）
        let split = b64.len() / 2;
        let part1 = &b64[..split];
        let part2 = &b64[split..];
        let multi_framed = format!(
            "{:x}\r\n{part1}\r\n{:x}\r\n{part2}\r\n0\r\n",
            part1.len(),
            part2.len()
        );
        assert_eq!(deframe_micloud_body(&multi_framed), b64);
        assert_eq!(
            micloud_decrypt_response(&multi_framed, &ssecurity).expect("multi frame decrypt"),
            payload
        );
        let decoded_multi =
            decode_micloud_response_json(200, &multi_framed, &ssecurity).expect("multi frame json");
        assert_eq!(decoded_multi["code"], 0);

        // 3. @json: 明文前缀与未分帧单行 Base64（即使前缀恰为十六进制字符也不得误判）
        let at_json = format!("@json:{payload}");
        let decoded_at = decode_micloud_response_json(200, &at_json, &ssecurity).expect("@json");
        assert_eq!(decoded_at["code"], 0);
        let plain_hex_like = "deadbeef";
        assert_eq!(deframe_micloud_body(plain_hex_like), plain_hex_like);

        // 4. 损坏密文必须显式报错且归类为 InvalidState，不得静默吞错
        let bad = decode_micloud_response_json(200, "10\r\nnot-valid-base64\r\n", &ssecurity)
            .map_err(|err| tag_cloud_error(CloudSyncReason::InvalidState, err));
        assert!(bad.is_err());
        assert_eq!(
            classify_cloud_error(&bad.unwrap_err()),
            CloudSyncReason::InvalidState
        );
    }

    #[test]
    fn micloud_request_retries_80005_but_stops_on_11008_with_either_header_state() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let ssecurity = base64::engine::general_purpose::STANDARD.encode(b"1234567890abcdef");
        let root = std::env::temp_dir().join(format!("micloud-mock-{}", Uuid::new_v4()));
        crate::services::micloud::passport::insert_test_cloud_sid_token(
            &root,
            crate::services::micloud::passport::CloudSidToken {
                sid: SID_MICLOUD.into(),
                user_id: "fixture-uid-01".into(),
                c_user_id: "fixture-cuid-01".into(),
                service_token: "fixture-svc-token".into(),
                ssecurity: ssecurity.clone(),
                expires_at_ms: u64::MAX / 2,
            },
        );

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");

        rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind loopback");
            let addr = listener.local_addr().expect("local addr");
            let ssec_srv = ssecurity.clone();

            let server = tokio::spawn(async move {
                let mut seen = Vec::<(String, Option<String>, Option<String>)>::new();
                for idx in 0..5 {
                    let (mut stream, _) = listener.accept().await.expect("accept");
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.expect("read req");
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let mut lines = req.lines();
                    let first_line = lines.next().unwrap_or_default().to_string();
                    let mut x_e2ee = None;
                    let mut x_e2ee_status = None;
                    for line in lines {
                        if line.trim().is_empty() {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("x-e2ee") {
                                x_e2ee = Some(v.trim().to_string());
                            } else if k.eq_ignore_ascii_case("x-e2ee-status") {
                                x_e2ee_status = Some(v.trim().to_string());
                            }
                        }
                    }

                    // 校验 GET 查询签名
                    let target = first_line.split_whitespace().nth(1).unwrap_or("/");
                    let parsed = reqwest::Url::parse(&format!("http://127.0.0.1{target}"))
                        .expect("parse target");
                    let mut got_sig = String::new();
                    let mut verify_map = BTreeMap::new();
                    for (k, v) in parsed.query_pairs() {
                        if k == "signature" {
                            got_sig = v.into_owned();
                        } else {
                            verify_map.insert(k.into_owned(), v.into_owned());
                        }
                    }
                    let expected_sig =
                        micloud_gen_signature("GET", parsed.path(), &verify_map, &ssec_srv);
                    assert_eq!(got_sig, expected_sig, "signature mismatch on req #{idx}");

                    seen.push((parsed.path().to_string(), x_e2ee.clone(), x_e2ee_status.clone()));

                    // 模拟真实小米云网关：一旦携带 X-E2EE，立即返回“服务维护中,请等待”
                    let resp_json = if x_e2ee.is_some() {
                        json!({"code": -1, "reason": "服务维护中,请等待"})
                    } else if parsed.path() == "/mic/todo/pc/v1/user/records" {
                        json!({"code": 11008, "description": "模拟云端原文", "retriable": false})
                    } else if parsed.path() == "/mic/note/pc/v3.1/user/full" {
                        json!({"code": 0, "data": {"entries": [{"id": "42"}], "lastPage": true}})
                    } else if parsed.path() == "/mic/gallery/pc/v3/user/full"
                        && x_e2ee_status.as_deref() != Some("true")
                    {
                        json!({"code": 80005, "description": "E2EE_STATE_MISMATCH"})
                    } else {
                        json!({"code": 0, "data": {"content": [{"id": "88"}], "lastPage": true}})
                    };

                    let enc_b64 = micloud_encrypt_param(&resp_json.to_string(), &ssec_srv)
                        .expect("encrypt resp");
                    let mid = enc_b64.len() / 2;
                    let framed = format!(
                        "{:x}\r\n{}\r\n{:x}\r\n{}\r\n0\r\n",
                        mid,
                        &enc_b64[..mid],
                        enc_b64.len() - mid,
                        &enc_b64[mid..]
                    );
                    let http_resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        framed.len(),
                        framed
                    );
                    stream.write_all(http_resp.as_bytes()).await.expect("write resp");
                }
                seen
            });

            let client = MiCloudAccountClient::new(
                "fixture-uid-01".into(),
                "fixture-pass-token".into(),
                "fixture-cuid-01".into(),
                root.clone(),
            );
            client.use_plain_fixture();
            let base = format!("http://{addr}");

            // 1. 常规同步请求：不带 X-E2EE 和 X-E2EE-STATUS，多帧响应正常解包
            let note_params = BTreeMap::from([
                ("syncTag".into(), "0".into()),
                ("limit".into(), "50".into()),
            ]);
            let note_data = client
                .micloud_request("GET", &base, "/mic/note/pc/v3.1/user/full", &note_params)
                .await
                .expect("note sync succeeds without X-E2EE");
            assert_eq!(note_data["entries"][0]["id"], "42");
            assert!(!client.e2ee_enabled.load(std::sync::atomic::Ordering::Acquire));

            let error = client.list_todos_from_host(&base).await.unwrap_err();
            assert_eq!(classify_cloud_error(&error), CloudSyncReason::E2eeRequired);
            assert_eq!(classify_cloud_error(&error).as_log_code(), "not_supported");
            let wrapped = error.context("模拟请求上下文");
            let notice = cloud_e2ee_notice(&wrapped).unwrap();
            assert!(notice.contains("端到端加密") && notice.contains("11008"));
            assert!(!notice.contains("模拟"));
            assert!(!client.e2ee_enabled.load(std::sync::atomic::Ordering::Acquire));

            // 受限后的普通写入必须在本地终止，不占用模拟服务端的下一次请求。
            let denied = client
                .clone()
                .micloud_request("POST", &base, "/mic/todo/pc/v1/user/records", &BTreeMap::new())
                .await
                .unwrap_err();
            assert!(cloud_e2ee_notice(&denied).unwrap().contains("已停止普通写入"));

            // 遇 80005 时自动翻转 e2ee_enabled 仅补发 X-E2EE-STATUS: true（仍不带 X-E2EE）
            let gal_params = BTreeMap::from([("limit".into(), "50".into())]);
            let gal_data = client
                .micloud_request("GET", &base, "/mic/gallery/pc/v3/user/full", &gal_params)
                .await
                .expect("gallery sync recovers after 80005");
            assert_eq!(gal_data["content"][0]["id"], "88");
            assert!(client.e2ee_enabled.load(std::sync::atomic::Ordering::Acquire));

            let error = client.list_todos_from_host(&base).await.unwrap_err();
            assert_eq!(classify_cloud_error(&error), CloudSyncReason::E2eeRequired);
            assert!(client.e2ee_enabled.load(std::sync::atomic::Ordering::Acquire));

            let seen = server.await.expect("server join");
            assert_eq!(seen.len(), 5);
            assert!(seen.iter().all(|(_, e2ee, _)| e2ee.is_none()));
            assert_eq!(seen[0].2, None);
            assert_eq!(seen[1].2, None);
            assert_eq!(seen[2].2, None);
            assert_eq!(seen[3].2.as_deref(), Some("true"));
            assert_eq!(seen[4].2.as_deref(), Some("true"));
        });

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn redirected_get_includes_extra_query_in_signature_and_todo_sync_token_serializes_object() {
        use crate::host::logging::Reason;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // 1. 308 跳转保留额外查询参数（region=cn）时，signature 必须覆盖全量查询参数
        let ssecurity = base64::engine::general_purpose::STANDARD.encode(b"1234567890abcdef");
        let redirected = reqwest::Url::parse(
            "https://cnbj2-noteapi.micloud.xiaomi.net/mic/note/pc/v3.1/user/full?region=cn&limit=old&signature=old",
        )
        .unwrap();
        let params = BTreeMap::from([("limit".into(), "50".into())]);
        let extra = BTreeMap::from([("region".into(), "cn".into())]);
        let signed = micloud_prepare_params_with_extra_query(
            "GET",
            redirected.path(),
            &params,
            &extra,
            &ssecurity,
        )
        .unwrap();
        let final_url = signed_get_url(redirected.clone(), &signed);
        let mut wire_params = BTreeMap::new();
        let mut wire_sig = String::new();
        for (k, v) in final_url.query_pairs() {
            if k == "signature" {
                wire_sig = v.into_owned();
            } else {
                wire_params.insert(k.into_owned(), v.into_owned());
            }
        }
        assert_eq!(
            wire_sig,
            micloud_gen_signature("GET", final_url.path(), &wire_params, &ssecurity)
        );

        // 2. Todo syncToken 对象序列化与跨页拉取
        let obj_token = json!({"obj": "CwABAAAA_fixture"});
        assert_eq!(
            extract_todo_sync_token(Some(&obj_token)).as_deref(),
            Some(r#"{"obj":"CwABAAAA_fixture"}"#)
        );
        assert_eq!(extract_todo_sync_token(Some(&json!({}))), None);

        let root = std::env::temp_dir().join(format!("micloud-todo-{}", Uuid::new_v4()));
        crate::services::micloud::passport::insert_test_cloud_sid_token(
            &root,
            crate::services::micloud::passport::CloudSidToken {
                sid: SID_MICLOUD.into(),
                user_id: "fixture-uid-02".into(),
                c_user_id: "fixture-cuid-02".into(),
                service_token: "fixture-svc-token-2".into(),
                ssecurity: ssecurity.clone(),
                expires_at_ms: u64::MAX / 2,
            },
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind loopback");
            let addr = listener.local_addr().expect("local addr");
            let ssec_srv = ssecurity.clone();
            let server = tokio::spawn(async move {
                let mut page2_token = None;
                for page in 0..2 {
                    let (mut stream, _) = listener.accept().await.expect("accept");
                    let mut buf = vec![0u8; 8192];
                    let n = stream.read(&mut buf).await.expect("read");
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let target = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let parsed = reqwest::Url::parse(&format!("http://127.0.0.1{target}")).unwrap();
                    if page == 1 {
                        let enc_tok = parsed
                            .query_pairs()
                            .find(|(k, _)| k == "syncToken")
                            .map(|(_, v)| v.into_owned())
                            .expect("page 2 syncToken");
                        page2_token = Some(
                            micloud_decrypt_response(&enc_tok, &ssec_srv).expect("dec syncToken"),
                        );
                    }
                    let resp_json = if page == 0 {
                        json!({
                            "code": 0,
                            "data": {
                                "hasMore": true,
                                "syncToken": {"obj": "CwABAAAA_fixture"},
                                "records": [{
                                    "id": "101", "eTag": "e1", "status": "normal",
                                    "contentJson": {"entity": {"id": 1, "content": "第一页待办", "plainText": "第一页待办", "isFinish": 0}}
                                }]
                            }
                        })
                    } else {
                        json!({
                            "code": 0,
                            "data": {
                                "hasMore": false,
                                "syncToken": {"obj": "CwABAAAA_fixture_end"},
                                "records": [{
                                    "id": "102", "eTag": "e2", "status": "normal",
                                    "contentJson": {"entity": {"id": 2, "content": "第二页待办", "plainText": "第二页待办", "isFinish": 0}}
                                }]
                            }
                        })
                    };
                    let enc = micloud_encrypt_param(&resp_json.to_string(), &ssec_srv).unwrap();
                    let framed = format!("{:x}\r\n{enc}\r\n", enc.len());
                    let http_resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        framed.len(),
                        framed
                    );
                    stream.write_all(http_resp.as_bytes()).await.unwrap();
                }
                page2_token
            });

            let client = MiCloudAccountClient::new(
                "fixture-uid-02".into(),
                "fixture-pass-token".into(),
                "fixture-cuid-02".into(),
                root.clone(),
            );
            client.use_plain_fixture();
            let todos = client
                .list_todos_from_host(&format!("http://{addr}"))
                .await
                .expect("two-page todos");
            assert_eq!(todos.len(), 2);
            assert_eq!(
                server.await.unwrap().as_deref(),
                Some(r#"{"obj":"CwABAAAA_fixture"}"#)
            );
        });
        let _ = fs::remove_dir_all(root);

        // 3. 错误分类与脱敏日志 Reason::from_code 严格对齐
        let err_unavail = tagged_cloud_error(CloudSyncReason::Unavailable, "维护中");
        assert_eq!(
            Reason::from_code(classify_cloud_error(&err_unavail).as_log_code()),
            Some(Reason::Unavailable)
        );
        let err_auth = tagged_cloud_error(CloudSyncReason::Authentication, "凭证失效");
        assert_eq!(
            Reason::from_code(classify_cloud_error(&err_auth).as_log_code()),
            Some(Reason::Authentication)
        );
        let err_unsup = tagged_cloud_error(CloudSyncReason::Unsupported, "E2EE");
        assert_eq!(
            Reason::from_code(classify_cloud_error(&err_unsup).as_log_code()),
            Some(Reason::Unsupported)
        );
    }

    #[test]
    fn test_micloud_aes_cbc_roundtrip_and_signature() {
        let ssecurity = base64::engine::general_purpose::STANDARD.encode(b"1234567890abcdef");
        let mut raw_params = BTreeMap::new();
        raw_params.insert("syncTag".to_string(), "0".to_string());
        raw_params.insert("limit".to_string(), "50".to_string());
        raw_params.insert("_nonce".to_string(), "plain_nonce".to_string());

        let prepared = micloud_prepare_params(
            "GET",
            "/mic/note/pc/v3.1/user/full",
            &raw_params,
            &ssecurity,
        )
        .expect("prepare params");
        assert_eq!(
            prepared.get("_nonce").map(String::as_str),
            Some("plain_nonce")
        );
        let enc_limit = prepared.get("limit").expect("encrypted limit");
        let dec_limit =
            micloud_decrypt_response(enc_limit, &ssecurity).expect("decrypt limit param");
        assert_eq!(dec_limit, "50");
        assert!(prepared.contains_key("signature"));
    }

    #[test]
    fn test_micloud_aes256_cbc_roundtrip() {
        let ssecurity =
            base64::engine::general_purpose::STANDARD.encode(b"0123456789abcdef0123456789abcdef");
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
