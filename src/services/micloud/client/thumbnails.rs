//! 相册缩略图的地址和加密信息必须来自同一响应，刷新地址时不能复用旧封装。

use super::{
    e2ee::{Business, Record},
    *,
};
use anyhow::{ensure, Result};
use base64::engine::general_purpose::STANDARD;

const MAX_THUMB_BYTES: usize = 512 * 1024;

pub(super) fn preferred(item: &Value) -> &Value {
    if item["thumbnailInfo"]["data"]
        .as_str()
        .is_some_and(|s| !s.is_empty())
    {
        &item["thumbnailInfo"]
    } else {
        &item["bigThumbnailInfo"]
    }
}

pub(super) fn metadata(item: &Value) -> Value {
    preferred(item)["encryptInfo"].clone()
}

pub(super) fn generate(bytes: &[u8]) -> Result<[Vec<u8>; 2]> {
    let image = image::load_from_memory(bytes)?;
    let resize = |size| -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let rgb = image.thumbnail(size, size).to_rgb8();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85).encode_image(&rgb)?;
        Ok(out)
    };
    Ok([resize(270)?, resize(1080)?])
}

impl MiCloudAccountClient {
    /// 普通缩略图沿用本地缓存，受保护的预览仅附在本次返回值中。
    pub(crate) async fn prefetch_media_thumbnails(
        &self,
        medias: &mut [CloudMediaView],
        limit: usize,
    ) {
        let Ok(http) = kss::http() else { return };
        for media in medias
            .iter_mut()
            .filter(|m| m.local_thumb_path.is_none())
            .take(limit)
        {
            if self.checked_keys().is_err() {
                break;
            }
            let _ = self.prefetch_one(&http, media).await;
        }
    }

    async fn prefetch_one(&self, http: &reqwest::Client, media: &mut CloudMediaView) -> Result<()> {
        let url = if media.small_thumb_url.is_empty() {
            &media.large_thumb_url
        } else {
            &media.small_thumb_url
        };
        let (mut bytes, info) = match kss::fetch(http, url, MAX_THUMB_BYTES).await {
            Ok(bytes) => (bytes, media.thumb_info.take()),
            Err(_) => {
                let (url, info) = self.fetch_fresh_thumb_url(&media.file_id).await?;
                (kss::fetch(http, &url, MAX_THUMB_BYTES).await?, info)
            }
        };
        let protected = self.checked_keys()?.is_some();
        if !info.is_null() {
            let record = self.open_record(&info, Business::Gallery)?;
            kss::verify_digest(&bytes, &info["encryptedSha1"])?;
            record.transform(0, &mut bytes)?;
        }
        image::guess_format(&bytes)?;
        if protected {
            media.session_thumb = Some(STANDARD.encode(bytes));
        } else {
            ensure!(
                media
                    .file_id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')),
                "缩略图标识无效"
            );
            let dest =
                micloud_thumbs_dir(&self.data_dir).join(format!("{}_small.jpg", media.file_id));
            fs::write(&dest, bytes)?;
            media.local_thumb_path = Some(dest);
        }
        Ok(())
    }

    /// 两种尺寸各自携带完整的 encryptInfo，独立生成随机密钥和 IV，避免重复上传相同图片时重复使用封装随机数。
    pub(super) async fn upload_thumbnails(&self, id: &str, mut thumbs: [Vec<u8>; 2]) -> Result<()> {
        let keys = self.checked_keys()?.context("缩略图需要授权")?;
        let mut infos = Vec::new();
        for (resolution, bytes) in [270, 1080].into_iter().zip(&mut thumbs) {
            let record = Record::new();
            let mut info = record.wrap(keys, Business::Gallery)?;
            record.transform(0, bytes)?;
            let sha1 = kss::digest(bytes);
            info["encryptedSha1"] = json!(sha1);
            infos.push(json!({"requestThumbMeta":{
                "resolution":resolution, "sha1":sha1, "size":bytes.len(),
                "md5":crate::host::legacy_digest::md5_hex_lower(bytes)
            }, "encryptInfo":info}));
        }
        let mut params = BTreeMap::from([
            ("creatorId".into(), self.user_id.clone()),
            ("thumbnailInfos".into(), serde_json::to_string(&infos)?),
        ]);
        let path = format!("/mic/gallery/pc/v3/user/full/{}", urlencoding::encode(id));
        let data = self
            .micloud_request(
                "POST",
                HOST_GALLERY,
                &format!("{path}/create/thumbnail"),
                &params,
            )
            .await?;
        let kss = &data["kss"];
        let node = kss["urls"][0].as_str().context("缺少缩略图上传节点")?;
        let mut commits = Vec::new();
        let http = kss::http()?;
        for ((name, bytes), info) in ["small", "large"].into_iter().zip(thumbs).zip(infos) {
            let slot = &kss[name];
            if slot["is_existed"] == true || slot["is_existed"] == 1 {
                continue;
            }
            let meta = slot["meta"].as_str().context("缩略图缺少分块信息")?;
            self.checked_keys()?;
            let response: Value = http
                .post(format!("{}/upload_thumbnail", node.trim_end_matches('/')))
                .query(&[("meta", meta)])
                .header(CONTENT_TYPE, "application/octet-stream")
                .body(bytes)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            ensure!(
                response["kss_state"] == "OK" && response["commit_meta"].is_string(),
                "缩略图上传失败"
            );
            let thumb = &info["requestThumbMeta"];
            commits.push(json!({"kssCommit":{
                "meta":meta, "sha1":thumb["sha1"], "size":thumb["size"], "resolution":thumb["resolution"],
                "commit_meta":response["commit_meta"], "clusterId":response["clusterId"].as_u64().unwrap_or(0),
                "kss_state":"OK"
            }, "encryptInfo":info["encryptInfo"]}));
        }
        if !commits.is_empty() {
            params.remove("thumbnailInfos");
            params.insert("commitMetas".into(), serde_json::to_string(&commits)?);
            self.micloud_request(
                "POST",
                HOST_GALLERY,
                &format!("{path}/commit/thumbnail"),
                &params,
            )
            .await?;
        }
        Ok(())
    }
}
