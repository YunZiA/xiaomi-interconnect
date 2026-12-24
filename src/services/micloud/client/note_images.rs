//! 笔记附件走 i.mi.com 的 note_img 接口，不写入相册。请求字段参考
//! LaelLuo/mi_note_mcp 的 src/client.ts，读取路径参考 Maple2085/miNotes。

use super::*;
use crate::note_document::MAX_IMAGE_BYTES;
use anyhow::ensure;
use base64::engine::general_purpose::STANDARD;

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
        ensure!(
            data.len() <= MAX_IMAGE_BYTES.div_ceil(3) * 4,
            "笔记图片过大"
        );
        let bytes = STANDARD.decode(data)?;
        let payload = upload_data(&bytes)?;
        let request = BTreeMap::from([("data".into(), payload.to_string())]);
        let ticket = self
            .imicom_request(
                "POST",
                "/file/v2/user/request_upload_file",
                &BTreeMap::new(),
                Some(&request),
            )
            .await?;
        let storage = &ticket["storage"];
        let kss = &storage["kss"];
        let upload_id = storage
            .get("uploadId")
            .filter(|v| !v.is_null())
            .context("笔记图片缺少上传凭据")?;
        let file_meta = kss["file_meta"].as_str().context("笔记图片缺少文件信息")?;
        let mut commits = Vec::new();
        if storage["exists"] != true {
            let node = kss["node_urls"][0]
                .as_str()
                .context("笔记图片缺少上传节点")?;
            let mut url = reqwest::Url::parse(&format!(
                "{}/upload_block_chunk",
                node.trim_end_matches('/')
            ))?;
            ensure!(url.scheme() == "https", "笔记图片上传节点不支持 HTTPS");
            let blocks = kss["block_metas"].as_array().context("缺少图片分块信息")?;
            ensure!(
                blocks.len() == bytes.chunks(KSS_BLOCK_SIZE).len(),
                "图片分块数量不匹配"
            );
            // 存储节点仅接收分块凭据，不能携带账号 Cookie。
            let http = crate::tls::client_builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(60))
                .build()?;
            for (meta, block) in blocks.iter().zip(bytes.chunks(KSS_BLOCK_SIZE)) {
                let block_meta = meta["block_meta"].as_str().context("缺少图片分块凭据")?;
                if meta["is_existed"] == true || meta["is_existed"] == 1 {
                    commits.push(json!({"commit_meta": block_meta}));
                    continue;
                }
                url.query_pairs_mut()
                    .clear()
                    .append_pair("chunk_pos", "0")
                    .append_pair("file_meta", file_meta)
                    .append_pair("block_meta", block_meta);
                let result: Value = http
                    .post(url.clone())
                    .header(CONTENT_TYPE, "application/octet-stream")
                    .body(block.to_vec())
                    .send()
                    .await
                    .context("上传笔记图片失败")?
                    .error_for_status()
                    .context("笔记图片上传节点返回错误")?
                    .json()
                    .await?;
                let commit = result["commit_meta"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .context("上传节点缺少确认信息")?;
                commits.push(json!({"commit_meta":commit}));
            }
        }
        let confirm = json!({"storage": {
            "uploadId": upload_id, "size": bytes.len(), "sha1": payload["storage"]["sha1"],
            "kss": {"file_meta": file_meta, "commit_metas": commits}
        }});
        let form = BTreeMap::from([("commit".into(), confirm.to_string())]);
        let saved = self
            .imicom_request(
                "POST",
                "/file/v2/user/commit",
                &BTreeMap::new(),
                Some(&form),
            )
            .await?;
        let id = json_val_to_string(saved.get("fileId"));
        ensure!(!id.is_empty(), "笔记图片缺少文件编号");
        Ok(id)
    }

    pub(crate) async fn get_note_image(&self, id: &str) -> anyhow::Result<String> {
        ensure!(!id.is_empty() && id.len() <= 512, "笔记图片编号无效");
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
