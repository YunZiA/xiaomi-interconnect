//! 记录密钥由指定版本的业务密钥封装。文本在进入业务模型前认证，文件使用同一封装和独立的分块计数器。

use super::{decode, number, required, Business, Keys, MiCloudAccountClient, Secret};
use aes::{Aes128, Aes192, Aes256};
use aes_gcm::{
    aead::{consts::U16, Aead},
    AesGcm, KeyInit,
};
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use serde_json::{json, Value};

const PREFIX: [u8; 16] = [
    1, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 126,
];

fn gcm(key: &[u8], iv: &[u8; 16], bytes: &[u8], seal: bool) -> Result<Vec<u8>> {
    macro_rules! apply {
        ($aes:ty) => {{
            let cipher = AesGcm::<$aes, U16>::new_from_slice(key)?;
            if seal {
                cipher.encrypt(iv.into(), bytes)
            } else {
                cipher.decrypt(iv.into(), bytes)
            }
        }};
    }
    match key.len() {
        16 => apply!(Aes128),
        24 => apply!(Aes192),
        32 => apply!(Aes256),
        _ => anyhow::bail!("云记录密钥长度无效"),
    }
    .map_err(|_| anyhow::anyhow!("云记录认证失败"))
}

pub(in super::super) struct Record {
    key: Secret,
    iv: [u8; 16],
}

impl Record {
    pub(in super::super) fn new() -> Self {
        Self {
            key: Secret::new(rand::random::<[u8; 32]>().to_vec()),
            iv: rand::random(),
        }
    }

    pub(in super::super) fn wrap(&self, keys: &Keys, business: Business) -> Result<Value> {
        let (version, app) = keys
            .versions(business)
            .last_key_value()
            .ok_or_else(required)?;
        let mut wrapped = gcm(app, &self.iv, &self.key, true)?;
        wrapped.extend_from_slice(&crc32fast::hash(&self.key).to_be_bytes());
        Ok(json!({
            "appKeyVersion": version, "recordIV": B64.encode(self.iv),
            "encryptedRecordKey": B64.encode(wrapped),
        }))
    }

    fn open(keys: &Keys, business: Business, info: &Value) -> Result<Self> {
        let version = number(&info["appKeyVersion"])?;
        let app = keys.versions(business).get(&version).ok_or_else(required)?;
        let iv: [u8; 16] = decode(info["recordIV"].as_str().context("缺少记录随机数")?)?
            .try_into()
            .map_err(|_| anyhow::anyhow!("记录随机数长度错误"))?;
        let wrapped = decode(
            info["encryptedRecordKey"]
                .as_str()
                .context("缺少记录密钥")?,
        )?;
        ensure!(
            matches!(wrapped.len(), 36 | 44 | 52),
            "记录密钥封装长度无效"
        );
        let (encrypted, crc) = wrapped.split_at(wrapped.len() - 4);
        let key = Secret::new(gcm(app, &iv, encrypted, false)?);
        ensure!(
            crc32fast::hash(&key).to_be_bytes() == crc,
            "记录密钥校验失败"
        );
        Ok(Self { key, iv })
    }

    /// 每个文本记录只加密一次，派生自同一正文的相同字段复用密文。
    pub(super) fn seal_text(&self, text: &str) -> Result<String> {
        let mut bytes = PREFIX.to_vec();
        bytes.extend(gcm(&self.key, &self.iv, text.as_bytes(), true)?);
        Ok(B64.encode(bytes))
    }

    fn open_text(&self, encoded: &str) -> Result<String> {
        let bytes = decode(encoded)?;
        let payload = bytes.strip_prefix(&PREFIX).context("不支持的云记录版本")?;
        String::from_utf8(gcm(&self.key, &self.iv, payload, false)?).context("云记录文本编码无效")
    }

    /// 偏移量以字节计，分块边界不要求按 AES 块大小对齐。
    pub(in super::super) fn transform(&self, offset: u64, bytes: &mut [u8]) -> Result<()> {
        use aes::cipher::{KeyIvInit, StreamCipher, StreamCipherSeek};
        macro_rules! apply {
            ($aes:ty) => {{
                let mut cipher = ctr::Ctr128BE::<$aes>::new_from_slices(&self.key, &self.iv)?;
                cipher.try_seek(offset)?;
                cipher.try_apply_keystream(bytes)?;
            }};
        }
        match self.key.len() {
            16 => apply!(Aes128),
            24 => apply!(Aes192),
            32 => apply!(Aes256),
            _ => anyhow::bail!("文件密钥长度无效"),
        }
        Ok(())
    }
}

impl MiCloudAccountClient {
    /// 最后一道出站检查。详情模型同时带解密正文和旧的 encryptInfo，单查字段是否存在不足以保证提交的是密文。
    pub(in super::super) fn validate_content_write(
        &self,
        path: &str,
        params: &std::collections::BTreeMap<String, String>,
    ) -> Result<()> {
        if let Some(entry) = params.get("entry") {
            let mut note: Value = serde_json::from_str(entry)?;
            if note["type"] != "folder" || note.get("content").is_some() {
                ensure!(!note["encryptInfo"].is_null(), "加密笔记缺少封装");
                self.open_fields(&mut note, &["content", "snippet", "subNotes"])?;
            }
        }
        if let Some(record) = params.get("record") {
            let mut record: Value = serde_json::from_str(record)?;
            let body = &mut record["contentJson"];
            ensure!(
                body.get("entity").is_none() && !body["encryptInfo"].is_null(),
                "加密待办封装无效"
            );
            self.open_fields(body, &["content", "plainText"])?;
        }
        let attachment = path.starts_with("/mic/file/");
        let original = path.starts_with("/mic/gallery/")
            && params.contains_key("data")
            && (path.ends_with("/full")
                || path.ends_with("/full/video")
                || path.ends_with("/storage"));
        if attachment || original {
            let info = params.get("encryptInfo").context("加密上传缺少文件封装")?;
            let business = if attachment {
                Business::Micloud
            } else {
                Business::Gallery
            };
            self.open_record(&serde_json::from_str(info)?, business)?;
        }
        Ok(())
    }

    pub(in super::super) fn open_record(&self, info: &Value, business: Business) -> Result<Record> {
        let result = self.checked_keys()?.ok_or_else(required).and_then(|keys| {
            let parsed;
            let info = if let Some(text) = info.as_str() {
                parsed = serde_json::from_str(text)?;
                &parsed
            } else {
                info
            };
            Record::open(keys, business, info)
        });
        if result
            .as_ref()
            .is_err_and(|err| super::super::cloud_e2ee_notice(err).is_some())
        {
            self.lock_content();
        }
        result
    }

    fn open_fields(&self, object: &mut Value, fields: &[&str]) -> Result<()> {
        let info = &object["encryptInfo"];
        if info.is_null() {
            return Ok(());
        }
        let record = self.open_record(info, Business::Micloud)?;
        for name in fields {
            match &object[*name] {
                Value::String(s) if !s.is_empty() => object[*name] = json!(record.open_text(s)?),
                Value::Null | Value::String(_) => {}
                _ => anyhow::bail!("加密记录字段格式无效"),
            }
        }
        Ok(())
    }

    pub(in super::super) fn open_note(&self, entry: &Value) -> Result<Value> {
        let mut entry = entry.clone();
        self.open_fields(&mut entry, &["content", "snippet", "subNotes"])?;
        Ok(entry)
    }

    pub(in super::super) fn open_todo(&self, record: &Value) -> Result<Value> {
        let mut record = record.clone();
        if let Some(cj) = record.get_mut("contentJson") {
            let entity = if cj.get("entity").is_some() {
                &mut cj["entity"]
            } else {
                cj
            };
            self.open_fields(entity, &["content", "plainText"])?;
        }
        Ok(record)
    }

    /// SDK 2.0.0 每条记录只提供一个随机数。不同明文不得以同一密钥和随机数重复调用 GCM。
    /// 可派生的笔记摘要留空，由读取端生成；无法无损写回的复合记录保留原件。
    pub(in super::super) async fn seal_entry(&self, entry: &mut Value, todo: bool) -> Result<()> {
        let Some(keys) = self.content_keys().await? else {
            ensure!(
                entry["encryptInfo"].is_null(),
                "加密状态已变化，请重新同步后编辑"
            );
            return Ok(());
        };
        let text = entry["content"].as_str().context("缺少云记录正文")?;
        if !entry["subNotes"].is_null() && entry["subNotes"] != "" {
            return Err(super::request::tagged_cloud_error(
                super::request::CloudSyncReason::EditUnsupported,
                "暂不支持编辑带子笔记的加密记录，原件未修改",
            ));
        }
        let preview = if todo { "plainText" } else { "snippet" };
        let identical = entry[preview].as_str() == Some(text);
        if todo && !identical {
            return Err(super::request::tagged_cloud_error(
                super::request::CloudSyncReason::EditUnsupported,
                "暂不支持改写复合加密待办的正文，仍可切换完成状态",
            ));
        }
        let record = Record::new();
        let encrypted = record.seal_text(text)?;
        entry[preview] = if identical {
            json!(encrypted)
        } else {
            json!("")
        };
        entry["content"] = json!(encrypted);
        entry["encryptInfo"] = record.wrap(keys, Business::Micloud)?;
        Ok(())
    }
}
