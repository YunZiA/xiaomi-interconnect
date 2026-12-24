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
mod find;
mod gallery;
mod note_images;
mod notes;
mod request;
mod snapshot;
mod todo;

#[derive(Clone)]
pub struct MiCloudAccountClient {
    data_dir: PathBuf,
    cache_gate: Option<super::passport::CacheWriteGate>,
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
            user_id,
            pass_token,
            c_user_id,
            e2ee_enabled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }
    pub(crate) fn with_cache_gate(mut self, gate: super::passport::CacheWriteGate) -> Self {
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
use find::parse_find_device_item;
#[cfg(test)]
use notes::parse_note_entry;
#[cfg(test)]
use request::{checked_cloud_redirect, signed_get_url};
#[cfg(test)]
use snapshot::keep_previous_on_error;
#[cfg(test)]
use todo::parse_todo_record;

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
        let mut errors = Vec::new();
        let kept = keep_previous_on_error(
            Err(anyhow::anyhow!("mock failure")),
            previous,
            "笔记",
            &mut errors,
        );
        assert_eq!(kept, vec!["mock-note"]);
        assert_eq!(errors, vec!["笔记"]);
        let empty = keep_previous_on_error(Ok(Vec::<&str>::new()), kept, "笔记", &mut errors);
        assert!(empty.is_empty());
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
