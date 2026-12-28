//! 笔记图片和相册共用的 KSS 分块。加密前计算文件与分块摘要，解密后再校验。
//! 笔记存储节点可另行要求传输封装，优先解除外层封装再处理记录密钥。

use super::{
    e2ee::{Business, Record},
    *,
};
use anyhow::{ensure, Result};
use zeroize::Zeroizing;

pub(super) fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha1::digest(bytes))
}

pub(super) fn verify_digest(bytes: &[u8], expected: &Value) -> Result<bool> {
    let Some(value) = expected.as_str().filter(|s| !s.is_empty()) else {
        return Ok(false);
    };
    ensure!(
        value.eq_ignore_ascii_case(&digest(bytes)),
        "云文件分块校验失败"
    );
    Ok(true)
}

fn transfer_key(kss: &Value, business: Business) -> Result<Option<Zeroizing<Vec<u8>>>> {
    if business == Business::Micloud {
        if let Some(key) = kss["secure_key"].as_str().filter(|s| !s.is_empty()) {
            return Ok(Some(Zeroizing::new(hex::decode(key)?)));
        }
    }
    Ok(None)
}

pub(super) fn http() -> Result<reqwest::Client> {
    Ok(crate::host::tls::client_builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(60))
        .build()?)
}

pub(super) async fn fetch(http: &reqwest::Client, url: &str, limit: usize) -> Result<Vec<u8>> {
    let mut response = http.get(url).send().await?;
    ensure!(response.status().is_success(), "云文件下载失败");
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            chunk.len() <= limit.saturating_sub(data.len()),
            "云文件分块过大"
        );
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

impl MiCloudAccountClient {
    pub(super) async fn prepare_upload(&self, business: Business) -> Result<bool> {
        let writes = match business {
            Business::Gallery => &self.content_access.gallery,
            Business::Micloud => &self.content_access.notes,
        };
        if !self.content_access.protected() {
            writes.check()?;
        }
        let protected = self.content_keys().await?.is_some();
        if !protected {
            writes.check()?;
        }
        Ok(protected)
    }

    pub(super) fn protect_file(
        &self,
        business: Business,
        bytes: &mut [u8],
        blocks: &mut [Value],
    ) -> Result<Option<Value>> {
        let Some(keys) = self.checked_keys()? else {
            return Ok(None);
        };
        ensure!(
            !bytes.is_empty() && blocks.len() == bytes.chunks(KSS_BLOCK_SIZE).len(),
            "云文件分块数量无效"
        );
        let record = Record::new();
        let mut info = record.wrap(keys, business)?;
        for (index, (block, chunk)) in blocks
            .iter_mut()
            .zip(bytes.chunks_mut(KSS_BLOCK_SIZE))
            .enumerate()
        {
            record.transform((index * KSS_BLOCK_SIZE) as u64, chunk)?;
            block["encryptedSha1"] = json!(digest(chunk));
        }
        // PC 4.0.5 的文件级封装取自第一个分块，其余密文摘要随各自分块发送。
        info["encryptedSha1"] = blocks[0]["encryptedSha1"].clone();
        Ok(Some(info))
    }

    pub(super) async fn upload_blocks(
        &self,
        business: Business,
        kss: &Value,
        bytes: &[u8],
    ) -> Result<Vec<Value>> {
        let http = http()?;
        let node = kss["node_urls"][0].as_str().context("缺少文件上传节点")?;
        let file_meta = kss["file_meta"].as_str().context("缺少文件上传信息")?;
        let blocks = kss["block_metas"]
            .as_array()
            .context("缺少文件分块元数据")?;
        ensure!(
            blocks.len() == bytes.chunks(KSS_BLOCK_SIZE).len(),
            "文件分块数量不匹配"
        );
        let transfer = transfer_key(kss, business)?;
        let mut commits = Vec::new();
        for (meta, chunk) in blocks.iter().zip(bytes.chunks(KSS_BLOCK_SIZE)) {
            let block_meta = meta["block_meta"].as_str().context("缺少分块凭据")?;
            if meta["is_existed"] == true || meta["is_existed"] == 1 {
                commits.push(json!({"commit_meta":block_meta}));
                continue;
            }
            let mut url = reqwest::Url::parse(&format!(
                "{}/upload_block_chunk",
                node.trim_end_matches('/')
            ))?;
            url.query_pairs_mut()
                .append_pair("chunk_pos", "0")
                .append_pair("file_meta", file_meta)
                .append_pair("block_meta", block_meta);
            let payload = match &transfer {
                Some(key) => crate::host::legacy_stream::rc4_crypt(key, chunk),
                None => chunk.to_vec(),
            };
            let protected = self.prepare_upload(business).await?;
            let mime = if !protected && business == Business::Micloud {
                "application/octet-stream"
            } else {
                "application/x-www-form-urlencoded"
            };
            let response = http
                .post(url)
                .header(CONTENT_TYPE, mime)
                .body(payload)
                .send()
                .await?;
            ensure!(response.status().is_success(), "上传云文件分块失败");
            let result: Value = response.json().await?;
            let commit = result["commit_meta"]
                .as_str()
                .filter(|s| !s.is_empty())
                .context("上传节点缺少确认信息")?;
            commits.push(json!({"commit_meta":commit}));
        }
        Ok(commits)
    }

    pub(super) async fn download_blocks(
        &self,
        business: Business,
        storage: &Value,
        sha1: &str,
        limit: usize,
    ) -> Result<Vec<u8>> {
        let http = http()?;
        let kss = &storage["kss"];
        let blocks = kss["blocks"]
            .as_array()
            .filter(|b| !b.is_empty())
            .context("缺少云文件分块")?;
        let transfer = transfer_key(kss, business)?;
        let record = storage
            .get("encryptInfo")
            .filter(|v| !v.is_null())
            .map(|info| self.open_record(info, business))
            .transpose()?;
        let mut data = Vec::new();
        let mut verified = true;
        for block in blocks {
            let url = block["url"]
                .as_str()
                .or_else(|| block["urls"][0].as_str())
                .context("缺少分块下载地址")?;
            let chunk = fetch(&http, url, KSS_BLOCK_SIZE.min(limit - data.len())).await?;
            self.checked_keys()?;
            let mut chunk = match &transfer {
                Some(key) => crate::host::legacy_stream::rc4_crypt(key, &chunk),
                None => chunk,
            };
            if let Some(record) = &record {
                verify_digest(&chunk, &block["encryptedSha1"])?;
                record.transform(data.len() as u64, &mut chunk)?;
            }
            verified &= verify_digest(&chunk, &block["sha1"])?;
            data.extend_from_slice(&chunk);
        }
        if !sha1.is_empty() {
            ensure!(digest(&data).eq_ignore_ascii_case(sha1), "云文件摘要不匹配");
        } else if record.is_some() {
            ensure!(verified, "加密文件缺少完整性校验信息");
        }
        ensure!(!data.is_empty(), "云文件为空");
        Ok(data)
    }
}
