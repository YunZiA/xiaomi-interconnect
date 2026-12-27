//! 云相册、媒体缩略图及 KSS 传输。

use super::*;
use e2ee::Business;

impl MiCloudAccountClient {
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
        let thumbs_dir = micloud_thumbs_dir(&self.data_dir);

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
                    let status = item
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("custom");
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
                        let thumb_info = thumbnails::metadata(item);
                        let local_thumb_path = (!self.content_access.protected()
                            && thumb_info.is_null()
                            && candidate_thumb.is_file())
                        .then_some(candidate_thumb);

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
                                thumb_info,
                                session_thumb: None,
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

    pub(super) async fn fetch_fresh_thumb_url(
        &self,
        file_id: &str,
    ) -> anyhow::Result<(String, Value)> {
        let mut params = BTreeMap::new();
        params.insert("ids".to_string(), file_id.to_string());
        let data = self
            .micloud_request(
                "GET",
                HOST_GALLERY,
                "/mic/gallery/pc/v3/user/galleries",
                &params,
            )
            .await?;
        let first = data
            .get("galleries")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .context("未找到媒体缩略图信息")?;
        let url = thumbnails::preferred(first)["data"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if url.is_empty() {
            bail!("缩略图地址为空");
        }
        Ok((url, thumbnails::metadata(first)))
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
            .micloud_request(
                "POST",
                HOST_GALLERY,
                "/mic/gallery/pc/v3/user/full/album",
                &params,
            )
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
        let thumbs_dir = micloud_thumbs_dir(&self.data_dir);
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
                let thumb_info = thumbnails::metadata(item);
                let local_thumb_path = (!self.content_access.protected()
                    && thumb_info.is_null()
                    && candidate_thumb.is_file())
                .then_some(candidate_thumb);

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
                    thumb_info,
                    session_thumb: None,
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
            format!(
                "/mic/gallery/pc/v3/user/full/video/{}/storage",
                media.file_id
            )
        } else {
            format!("/mic/gallery/pc/v3/user/full/{}/storage", media.file_id)
        };
        let data = self
            .micloud_request("GET", HOST_GALLERY, &path, &BTreeMap::new())
            .await?;
        let sha1 = data["content"]["sha1"].as_str().unwrap_or(&media.sha1);
        let limit = if media.size == 0 {
            usize::MAX
        } else {
            usize::try_from(media.size)?
        };
        let combined = self
            .download_blocks(Business::Gallery, &data, sha1, limit)
            .await?;
        anyhow::ensure!(
            media.size == 0 || combined.len() as u64 == media.size,
            "云相册文件长度不匹配"
        );
        anyhow::ensure!(
            Path::new(&media.file_name)
                .file_name()
                .is_some_and(|n| n == media.file_name.as_str()),
            "无效的云相册文件名"
        );
        fs::create_dir_all(target_dir).context("创建下载目录失败")?;
        let dest_path = unique_dest_path(target_dir, &media.file_name);
        self.checked_keys()?;
        use std::io::Write;
        let mut tmp = tempfile::NamedTempFile::new_in(target_dir)?;
        tmp.write_all(&combined)?;
        tmp.persist_noclobber(&dest_path)
            .context("写入下载文件失败")?;
        Ok(dest_path)
    }

    /// KSS 4MB 分块上传本地图片/视频到指定云相册 (`createUploadTask` -> `upload_block_chunk` -> `confirmUploadComplete`)
    pub async fn upload_media(&self, local_path: &Path, group_id: &str) -> anyhow::Result<String> {
        let protected = self.prepare_upload(Business::Gallery).await?;
        let mut bytes = fs::read(local_path)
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

        let thumbs = if protected && media_type == "image" {
            thumbnails::generate(&bytes).ok()
        } else {
            None
        };
        let info = self.protect_file(Business::Gallery, &mut bytes, &mut block_infos)?;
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
        create_params.insert("isClientUploadThumbnail".to_string(), protected.to_string());
        if let Some(info) = &info {
            create_params.insert("encryptInfo".into(), info.to_string());
        }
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
        let file_meta = kss.get("file_meta").and_then(Value::as_str).unwrap_or("");
        let commit_metas = self.upload_blocks(Business::Gallery, kss, &bytes).await?;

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
        if let Some(info) = &info {
            confirm_params.insert("encryptInfo".into(), info.to_string());
        }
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

        if let Some(thumbs) = thumbs {
            // 原图已提交成功，缩略图失败不能触发原图重传。
            let _ = self.upload_thumbnails(&file_id, thumbs).await;
        }
        Ok(file_id)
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
    crate::host::legacy_digest::md5_hex_lower(input)
}
