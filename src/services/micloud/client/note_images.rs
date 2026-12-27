//! 普通笔记图片沿用 i.mi.com 的 note_img 接口，参考 mi_note_mcp、miNotes。
//! 高级数据保护按小米互联服务 4.0.5 使用文件服务 v3，业务域为 micloud。

use super::*;
use crate::note_document::MAX_IMAGE_BYTES;
use anyhow::ensure;
use base64::engine::general_purpose::STANDARD;
use e2ee::Business;

fn upload_data(bytes: &[u8]) -> anyhow::Result<Value> {
    ensure!(
        !bytes.is_empty() && bytes.len() <= MAX_IMAGE_BYTES,
        "笔记图片大小不符合要求"
    );
    let (ext, mime) = match image::guess_format(bytes)? {
        image::ImageFormat::Png => ("png", "image/png"),
        image::ImageFormat::Jpeg => ("jpg", "image/jpeg"),
        image::ImageFormat::Gif => ("gif", "image/gif"),
        _ => bail!("笔记仅支持 PNG、JPEG、GIF 图片"),
    };
    let blocks: Vec<_> = bytes
        .chunks(KSS_BLOCK_SIZE)
        .map(|block| {
            json!({
                "blob": {}, "size": block.len(),
                "md5": crate::host::legacy_digest::md5_hex_lower(block),
                "sha1": hex::encode(Sha1::digest(block))
            })
        })
        .collect();
    Ok(json!({
        "type": "note_img",
        "storage": {
            "filename": format!("note.{ext}"), "size": bytes.len(),
            "mimeType": mime, "sha1": hex::encode(Sha1::digest(bytes)),
            "kss": { "block_infos": blocks }
        }
    }))
}

#[cfg(test)]
#[test]
fn note_upload_uses_image_type_and_splits_at_block_boundaries() {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.resize(KSS_BLOCK_SIZE + 11, 0);
    let data = upload_data(&bytes).unwrap();
    assert_eq!(data["type"], "note_img");
    assert_eq!(data["storage"]["mimeType"], "image/png");
    let blocks = data["storage"]["kss"]["block_infos"].as_array().unwrap();
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0]["size"], KSS_BLOCK_SIZE);
    assert_eq!(blocks[1]["size"], 11);
    assert!(upload_data(b"").is_err());
}

impl MiCloudAccountClient {
    pub(crate) async fn upload_note_image(&self, data: &str) -> anyhow::Result<String> {
        let protected = self.prepare_upload(Business::Micloud).await?;
        ensure!(
            data.len() <= MAX_IMAGE_BYTES.div_ceil(3) * 4,
            "笔记图片过大"
        );
        let mut bytes = STANDARD.decode(data)?;
        let mut payload = upload_data(&bytes)?;
        let mut blocks = payload["storage"]["kss"].take();
        let info = self.protect_file(
            Business::Micloud,
            &mut bytes,
            blocks["block_infos"]
                .as_array_mut()
                .context("缺少笔记分块")?,
        )?;
        let ticket = if let Some(info) = &info {
            payload["storage"].as_object_mut().unwrap().remove("kss");
            let request = BTreeMap::from([
                ("request".into(), payload.to_string()),
                ("kss".into(), blocks.to_string()),
                ("encryptInfo".into(), info.to_string()),
            ]);
            self.micloud_request(
                "POST",
                HOST_FILE,
                "/mic/file/v3/user/request_upload",
                &request,
            )
            .await?
        } else {
            payload["storage"]["kss"] = blocks;
            let request = BTreeMap::from([("data".into(), payload.to_string())]);
            self.imicom_request(
                "POST",
                "/file/v2/user/request_upload_file",
                &BTreeMap::new(),
                Some(&request),
            )
            .await?
        };
        let existing = json_val_to_string(ticket.get("fileId"));
        if !existing.is_empty() {
            return Ok(existing);
        }
        let storage = ticket.get("storage").unwrap_or(&ticket);
        let kss = &storage["kss"];
        let upload_id = storage
            .get("uploadId")
            .filter(|v| !v.is_null())
            .context("笔记图片缺少上传凭据")?;
        let file_meta = kss["file_meta"].as_str().context("笔记图片缺少文件信息")?;
        let commits = if storage["exists"] == true {
            Vec::new()
        } else {
            self.upload_blocks(Business::Micloud, kss, &bytes).await?
        };
        let confirm = json!({"storage": {
            "uploadId": upload_id, "size": bytes.len(), "sha1": payload["storage"]["sha1"],
            "kss": {"file_meta": file_meta, "commit_metas": commits}
        }});
        let mut form = BTreeMap::from([("commit".into(), confirm.to_string())]);
        let saved = if protected {
            form.insert(
                "encryptInfo".into(),
                info.context("附件加密信息缺失")?.to_string(),
            );
            self.micloud_request("POST", HOST_FILE, "/mic/file/v3/user/commit", &form)
                .await?
        } else {
            self.imicom_request(
                "POST",
                "/file/v2/user/commit",
                &BTreeMap::new(),
                Some(&form),
            )
            .await?
        };
        let id = json_val_to_string(saved.get("fileId"));
        ensure!(!id.is_empty(), "笔记图片缺少文件编号");
        Ok(id)
    }

    pub(crate) async fn get_note_image(&self, id: &str) -> anyhow::Result<String> {
        ensure!(!id.is_empty() && id.len() <= 512, "笔记图片编号无效");
        if self.content_keys().await?.is_some() {
            let params = BTreeMap::from([
                ("type".into(), "note_img".into()),
                ("fileId".into(), id.into()),
            ]);
            let result = self
                .micloud_request(
                    "GET",
                    HOST_FILE,
                    "/mic/file/v3/user/request_download",
                    &params,
                )
                .await?;
            let storage = &result["storage"];
            let digest = storage["sha1"].as_str().unwrap_or_default();
            let data = self
                .download_blocks(Business::Micloud, storage, digest, MAX_IMAGE_BYTES)
                .await?;
            image::guess_format(&data).context("笔记图片内容无效")?;
            return Ok(STANDARD.encode(data));
        }
        let http = Self::build_http_client(30)?;
        for refresh in [false, true] {
            let tok = exchange_pass_token_for_sid_async(
                &self.data_dir,
                &self.user_id,
                &self.pass_token,
                &self.c_user_id,
                SID_IMICOM,
                refresh,
                self.cache_gate.as_ref(),
            )
            .await?;
            let mut response = http
                .get(format!("{HOST_IMICOM}/file/full"))
                .query(&[("type", "note_img"), ("fileid", id)])
                .header(USER_AGENT, PASSPORT_UA)
                .header(
                    COOKIE,
                    format!("userId={}; serviceToken={}", tok.user_id, tok.service_token),
                )
                .send()
                .await?;
            if response.status() == reqwest::StatusCode::UNAUTHORIZED && !refresh {
                continue;
            }
            response.error_for_status_ref()?;
            let mut data = Vec::new();
            while let Some(chunk) = response.chunk().await? {
                ensure!(data.len() + chunk.len() <= MAX_IMAGE_BYTES, "笔记图片过大");
                data.extend_from_slice(&chunk);
            }
            image::guess_format(&data).context("笔记图片内容无效")?;
            return Ok(STANDARD.encode(data));
        }
        bail!("读取笔记图片失败")
    }
}
