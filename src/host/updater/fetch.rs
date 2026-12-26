//! 远端更新清单拉取（静态清单优先 + 404 回退 GitHub Releases API）与流式下载 `SHA-256` 校验。

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::sync::watch;

use super::{UpdateAssetSpec, UpdateChannel, UpdateManifest, PROJECT_RELEASES_URL};

const RELEASE_MANIFEST_URL: &str =
    "https://github.com/YunZiA/xiaomi-interconnect/releases/latest/download/update-manifest.json";
const NIGHTLY_MANIFEST_URL: &str =
    "https://github.com/YunZiA/xiaomi-interconnect/releases/download/nightly/update-manifest.json";
const RELEASE_API_URL: &str =
    "https://api.github.com/repos/YunZiA/xiaomi-interconnect/releases/latest";
const NIGHTLY_API_URL: &str =
    "https://api.github.com/repos/YunZiA/xiaomi-interconnect/releases/tags/nightly";

const ALLOWED_HTTPS_HOSTS: &[&str] = &[
    "github.com",
    "api.github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// 清单拉取结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FetchOutcome {
    Manifest(UpdateManifest),
    NoPublishedRelease,
}

/// 校验更新请求目标 URL 处于官方 GitHub HTTPS 白名单内。
pub fn validate_trusted_url(url: &str) -> Result<reqwest::Url> {
    let parsed = reqwest::Url::parse(url).context("无效的更新地址")?;
    let host = parsed.host_str().unwrap_or("");
    #[cfg(test)]
    if parsed.scheme() == "http" && host == "127.0.0.1" {
        return Ok(parsed);
    }
    if parsed.scheme() != "https" {
        bail!("拒绝非 HTTPS 更新地址: {url}");
    }
    if !ALLOWED_HTTPS_HOSTS
        .iter()
        .any(|allowed| host.eq_ignore_ascii_case(allowed))
    {
        bail!("拒绝非官方 GitHub 域名的更新地址: {host}");
    }
    Ok(parsed)
}

fn build_http_client(timeout: Duration) -> Result<reqwest::Client> {
    interconnect_core::sdk::util::tls::install_crypto_provider();
    reqwest::Client::builder()
        .user_agent(format!(
            "xiaomi-interconnect/{}",
            env!("CARGO_PKG_VERSION")
        ))
        .connect_timeout(Duration::from_secs(12))
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::limited(8))
        .build()
        .context("初始化更新 HTTP 客户端失败")
}

/// 按通道拉取更新清单：优先走静态 CDN `update-manifest.json`，404 时回退 GitHub Releases API。
pub async fn fetch_channel_manifest(channel: UpdateChannel) -> Result<FetchOutcome> {
    let (manifest_url, api_url) = match channel {
        UpdateChannel::Release => (RELEASE_MANIFEST_URL, RELEASE_API_URL),
        UpdateChannel::Nightly => (NIGHTLY_MANIFEST_URL, NIGHTLY_API_URL),
    };
    fetch_manifest_with_endpoints(channel, manifest_url, api_url).await
}

async fn fetch_manifest_with_endpoints(
    channel: UpdateChannel,
    manifest_url: &str,
    api_url: &str,
) -> Result<FetchOutcome> {
    let client = build_http_client(Duration::from_secs(20))?;
    let parsed_manifest = validate_trusted_url(manifest_url)?;

    let resp = client
        .get(parsed_manifest)
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .context("请求 GitHub 更新清单失败")?;

    if resp.status().is_success() {
        validate_trusted_url(resp.url().as_str())?;
        let manifest: UpdateManifest = resp.json().await.context("解析 update-manifest.json 失败")?;
        return Ok(FetchOutcome::Manifest(manifest));
    }

    if resp.status() != reqwest::StatusCode::NOT_FOUND {
        bail!("拉取更新清单返回异常状态码 {}", resp.status().as_u16());
    }

    // 兼容尚未附带 update-manifest.json 的历史版本（如首版 v0.1.0），回退 GitHub Releases API。
    fetch_fallback_from_github_api(&client, channel, api_url).await
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    target_commitish: String,
    #[serde(default)]
    published_at: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
}

async fn fetch_fallback_from_github_api(
    client: &reqwest::Client,
    channel: UpdateChannel,
    api_url: &str,
) -> Result<FetchOutcome> {
    let parsed_api = validate_trusted_url(api_url)?;
    let resp = client
        .get(parsed_api)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28")
        .send()
        .await
        .context("回退请求 GitHub Releases API 失败")?;

    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(FetchOutcome::NoPublishedRelease);
    }
    if resp.status() == reqwest::StatusCode::FORBIDDEN {
        bail!("GitHub API 请求受限（速率限制），请稍后重试或前往发布页下载");
    }
    if !resp.status().is_success() {
        bail!("GitHub Releases API 返回状态码 {}", resp.status().as_u16());
    }

    let gh: GhRelease = resp.json().await.context("解析 GitHub Release JSON 失败")?;

    // 尽量拉取 SHA256SUMS.txt 或各包同名 .sha256 文件，补齐强制校验哈希。
    let mut checksums: HashMap<String, String> = HashMap::new();
    if let Some(sums) = gh.assets.iter().find(|a| a.name == "SHA256SUMS.txt") {
        if let Ok(url) = validate_trusted_url(&sums.browser_download_url) {
            if let Ok(r) = client.get(url).send().await {
                if r.status().is_success() {
                    if let Ok(text) = r.text().await {
                        parse_sha256_lines(&text, &mut checksums);
                    }
                }
            }
        }
    }

    let mut assets = Vec::new();
    for asset in &gh.assets {
        let Some((platform, kind)) = classify_asset_name(&asset.name) else {
            continue;
        };
        let mut sha256 = checksums.get(&asset.name).cloned().unwrap_or_default();
        if sha256.is_empty() {
            let sidecar_name = format!("{}.sha256", asset.name);
            let linux_sidecar = asset
                .name
                .strip_suffix(".tar.gz")
                .or_else(|| asset.name.strip_suffix(".deb"))
                .or_else(|| asset.name.strip_suffix(".AppImage"))
                .map(|stem| format!("{stem}.sha256"));
            if let Some(sidecar) = gh.assets.iter().find(|a| {
                a.name == sidecar_name
                    || linux_sidecar.as_deref() == Some(a.name.as_str())
            }) {
                if let Ok(url) = validate_trusted_url(&sidecar.browser_download_url) {
                    if let Ok(r) = client.get(url).send().await {
                        if r.status().is_success() {
                            if let Ok(text) = r.text().await {
                                parse_sha256_lines(&text, &mut checksums);
                                if let Some(found) = checksums.get(&asset.name) {
                                    sha256 = found.clone();
                                } else if let Some(first_hex) = extract_first_sha256(&text) {
                                    sha256 = first_hex;
                                }
                            }
                        }
                    }
                }
            }
        }
        assets.push(UpdateAssetSpec {
            name: asset.name.clone(),
            platform: platform.to_owned(),
            kind: kind.to_owned(),
            url: asset.browser_download_url.clone(),
            sha256,
            size: asset.size,
        });
    }

    let release_version = infer_release_version_from_assets(&gh.assets)
        .unwrap_or_else(|| gh.tag_name.trim_start_matches(['v', 'V']).to_owned());
    let base_version = release_version
        .split(['-', '+'])
        .next()
        .unwrap_or(&release_version)
        .to_owned();
    let git_sha = extract_commit_from_body(&gh.body)
        .unwrap_or_else(|| gh.target_commitish.clone());
    let ts14 = gh
        .published_at
        .chars()
        .filter(|c| c.is_ascii_digit())
        .take(14)
        .collect::<String>();
    let build_id = if channel == UpdateChannel::Nightly {
        format!("{release_version}+{ts14}")
    } else {
        let short = git_sha.chars().take(12).collect::<String>();
        if short.is_empty() || ts14.len() != 14 {
            release_version.clone()
        } else {
            format!("{release_version}+{short}.{ts14}")
        }
    };

    Ok(FetchOutcome::Manifest(UpdateManifest {
        schema_version: 1,
        channel,
        base_version,
        release_version,
        tag: gh.tag_name,
        build_id,
        git_sha,
        published_at_utc: gh.published_at,
        html_url: if gh.html_url.is_empty() {
            PROJECT_RELEASES_URL.to_owned()
        } else {
            gh.html_url
        },
        notes_markdown: gh.body,
        recent_releases: Vec::new(),
        assets,
    }))
}

/// 按产物文件名后缀分类 `(platform, kind)`。
pub fn classify_asset_name(name: &str) -> Option<(&'static str, &'static str)> {
    const MAP: &[(&str, &str, &str)] = &[
        ("-macos-arm64.zip", "macos-arm64", "zip"),
        ("-macos-arm64.dmg", "macos-arm64", "dmg"),
        ("-macos-x86_64.zip", "macos-x86_64", "zip"),
        ("-macos-x86_64.dmg", "macos-x86_64", "dmg"),
        ("-windows-x64.zip", "windows-x64", "zip"),
        ("-linux-amd64.AppImage", "linux-amd64", "appimage"),
        ("-linux-amd64.tar.gz", "linux-amd64", "tar.gz"),
        ("-linux-amd64.deb", "linux-amd64", "deb"),
        ("-linux-arm64.AppImage", "linux-arm64", "appimage"),
        ("-linux-arm64.tar.gz", "linux-arm64", "tar.gz"),
        ("-linux-arm64.deb", "linux-arm64", "deb"),
        ("-linux-loong64.tar.gz", "linux-loong64", "tar.gz"),
        ("-linux-loong64.deb", "linux-loong64", "deb"),
        ("-linux-riscv64.tar.gz", "linux-riscv64", "tar.gz"),
        ("-linux-riscv64.deb", "linux-riscv64", "deb"),
    ];
    MAP.iter()
        .find(|(suffix, _, _)| name.ends_with(suffix))
        .map(|(_, platform, kind)| (*platform, *kind))
}

fn infer_release_version_from_assets(assets: &[GhAsset]) -> Option<String> {
    for asset in assets {
        if let Some(rest) = asset.name.strip_prefix("xiaomi-interconnect-") {
            for marker in ["-macos-", "-windows-", "-linux-"] {
                if let Some((ver, _)) = rest.split_once(marker) {
                    if !ver.is_empty() {
                        return Some(ver.to_owned());
                    }
                }
            }
        }
    }
    None
}

fn extract_commit_from_body(body: &str) -> Option<String> {
    for line in body.lines() {
        if line.contains("构建提交") {
            if let Some(start) = line.find('`') {
                if let Some(end) = line[start + 1..].find('`') {
                    let sha = &line[start + 1..start + 1 + end];
                    if sha.len() >= 7 && sha.chars().all(|c| c.is_ascii_hexdigit()) {
                        return Some(sha.to_ascii_lowercase());
                    }
                }
            }
        }
    }
    None
}

fn parse_sha256_lines(text: &str, out: &mut HashMap<String, String>) {
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        let Some(file) = parts.next() else { continue };
        if hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()) {
            let name = file.trim_start_matches('*');
            out.insert(name.to_owned(), hash.to_ascii_lowercase());
        }
    }
}

fn extract_first_sha256(text: &str) -> Option<String> {
    text.split_whitespace()
        .find(|tok| tok.len() == 64 && tok.chars().all(|c| c.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase)
}

/// 流式下载安装包并强制执行 `SHA-256` 完整性校验。
pub async fn download_and_verify(
    asset_url: &str,
    expected_sha256: &str,
    staging_dir: &Path,
    file_name: &str,
    mut cancel_rx: watch::Receiver<bool>,
    mut on_progress: impl FnMut(u64, u64),
) -> Result<PathBuf> {
    let expected = expected_sha256.trim().to_ascii_lowercase();
    if expected.len() != 64 || !expected.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("更新包缺少有效的 SHA-256 校验值，出于安全原因拒绝自动下载安装");
    }
    if file_name.is_empty()
        || file_name.contains('/')
        || file_name.contains('\\')
        || file_name.contains("..")
    {
        bail!("非法的更新包文件名: {file_name}");
    }

    let parsed_url = validate_trusted_url(asset_url)?;
    std::fs::create_dir_all(staging_dir).context("创建更新暂存目录失败")?;

    let final_path = staging_dir.join(file_name);
    let part_path = staging_dir.join(format!("{file_name}.part"));
    let _ = std::fs::remove_file(&part_path);

    let client = build_http_client(Duration::from_secs(600))?;
    let mut resp = client
        .get(parsed_url)
        .send()
        .await
        .context("连接更新包下载地址失败")?;
    if !resp.status().is_success() {
        bail!("下载更新包失败，HTTP 状态码 {}", resp.status().as_u16());
    }
    validate_trusted_url(resp.url().as_str())?;

    let total_bytes = resp.content_length().unwrap_or(0);
    let mut file = std::fs::File::create(&part_path).context("创建更新临时文件失败")?;
    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;
    let mut last_report = Instant::now();
    on_progress(0, total_bytes);

    loop {
        let chunk = tokio::select! {
            biased;
            res = cancel_rx.changed() => {
                if res.is_ok() && *cancel_rx.borrow() {
                    drop(file);
                    let _ = std::fs::remove_file(&part_path);
                    bail!("已取消下载更新");
                }
                continue;
            }
            next = resp.chunk() => next.context("读取更新包数据流失败")?,
        };
        let Some(bytes) = chunk else {
            break;
        };
        if let Err(err) = file.write_all(&bytes) {
            drop(file);
            let _ = std::fs::remove_file(&part_path);
            return Err(anyhow!("写入更新临时文件失败: {err}"));
        }
        hasher.update(&bytes);
        downloaded = downloaded.saturating_add(bytes.len() as u64);
        if last_report.elapsed() >= Duration::from_millis(120) {
            on_progress(downloaded, total_bytes.max(downloaded));
            last_report = Instant::now();
        }
    }

    file.flush().context("刷新更新临时文件失败")?;
    drop(file);
    on_progress(downloaded, total_bytes.max(downloaded));

    let actual = hex::encode(hasher.finalize());
    if actual != expected {
        let _ = std::fs::remove_file(&part_path);
        bail!("更新包 SHA-256 校验失败（文件可能已损坏或被篡改）");
    }

    if final_path.exists() {
        let _ = std::fs::remove_file(&final_path);
    }
    std::fs::rename(&part_path, &final_path).context("提交已校验更新包失败")?;
    Ok(final_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_http(
        routes: Vec<(&'static str, u16, &'static str, Vec<u8>)>,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let routes = routes.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    if let Some((_, status, content_type, body)) =
                        routes.iter().find(|(p, _, _, _)| *p == path)
                    {
                        let header = format!(
                            "HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(header.as_bytes()).await;
                        let _ = sock.write_all(body).await;
                    } else {
                        let _ = sock
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    }
                });
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn fetches_manifest_directly_and_falls_back_to_api_on_404() {
        let payload = b"demo-binary-payload".to_vec();
        let digest = hex::encode(Sha256::digest(&payload));

        // 1. 直接命中 update-manifest.json
        let manifest_json = serde_json::to_vec(&UpdateManifest {
            schema_version: 1,
            channel: UpdateChannel::Nightly,
            base_version: "0.1.0".into(),
            release_version: "0.1.0-nightly.20261225.da220f1".into(),
            tag: "nightly".into(),
            build_id: "0.1.0-nightly.20261225.da220f1+20261225153000".into(),
            git_sha: "da220f1".into(),
            published_at_utc: "2026-12-25 15:30:00 UTC".into(),
            html_url: "https://github.com/YunZiA/xiaomi-interconnect/releases/tag/nightly".into(),
            notes_markdown: "- fix: demo".into(),
            recent_releases: Vec::new(),
            assets: vec![UpdateAssetSpec {
                name: "xiaomi-interconnect-0.1.0-nightly.20261225.da220f1-macos-arm64.zip".into(),
                platform: "macos-arm64".into(),
                kind: "zip".into(),
                url: "https://github.com/YunZiA/xiaomi-interconnect/releases/download/nightly/a.zip"
                    .into(),
                sha256: digest.clone(),
                size: payload.len() as u64,
            }],
        })
        .unwrap();

        let base_direct = spawn_mock_http(vec![(
            "/manifest.json",
            200,
            "application/json",
            manifest_json,
        )])
        .await;
        let outcome = fetch_manifest_with_endpoints(
            UpdateChannel::Nightly,
            &format!("{base_direct}/manifest.json"),
            &format!("{base_direct}/api"),
        )
        .await
        .unwrap();
        assert!(matches!(outcome, FetchOutcome::Manifest(m) if m.tag == "nightly"));

        // 2. 清单 404 时自动回退 GitHub Releases API + SHA256SUMS.txt
        let sums = format!("{digest}  xiaomi-interconnect-0.2.0-windows-x64.zip\n").into_bytes();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_fb = format!("http://{addr}");
        let api_body = serde_json::json!({
            "tag_name": "v0.2.0",
            "target_commitish": "abcdef123456",
            "published_at": "2026-12-26T08:00:00Z",
            "html_url": "https://github.com/YunZiA/xiaomi-interconnect/releases/tag/v0.2.0",
            "body": "## 更新日志\n- feat: test",
            "assets": [
                {
                    "name": "SHA256SUMS.txt",
                    "browser_download_url": format!("{base_fb}/SHA256SUMS.txt"),
                    "size": sums.len()
                },
                {
                    "name": "xiaomi-interconnect-0.2.0-windows-x64.zip",
                    "browser_download_url": format!("{base_fb}/pkg.zip"),
                    "size": payload.len()
                }
            ]
        })
        .to_string()
        .into_bytes();

        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let api_body = api_body.clone();
                let sums = sums.clone();
                let payload = payload.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, ct, body) = match path {
                        "/api" => (200, "application/json", api_body),
                        "/SHA256SUMS.txt" => (200, "text/plain", sums),
                        "/pkg.zip" => (200, "application/octet-stream", payload),
                        _ => (404, "text/plain", Vec::new()),
                    };
                    let header = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                });
            }
        });

        let fallback = fetch_manifest_with_endpoints(
            UpdateChannel::Release,
            &format!("{base_fb}/missing.json"),
            &format!("{base_fb}/api"),
        )
        .await
        .unwrap();
        let FetchOutcome::Manifest(m) = fallback else {
            panic!("预期回退解析出正式版清单");
        };
        assert_eq!(m.base_version, "0.2.0");
        assert_eq!(m.assets.len(), 1);
        assert_eq!(m.assets[0].sha256, digest);

        // 3. 流式下载校验成功与篡改拒绝
        let tmp = tempfile::tempdir().unwrap();
        let (_tx, rx) = watch::channel(false);
        let ok_path = download_and_verify(
            &format!("{base_fb}/pkg.zip"),
            &digest,
            tmp.path(),
            "pkg.zip",
            rx.clone(),
            |_, _| {},
        )
        .await
        .unwrap();
        assert!(ok_path.is_file());

        let bad_hash = "0".repeat(64);
        let err = download_and_verify(
            &format!("{base_fb}/pkg.zip"),
            &bad_hash,
            tmp.path(),
            "bad.zip",
            rx,
            |_, _| {},
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("SHA-256"));
        assert!(!tmp.path().join("bad.zip.part").exists());
        assert!(!tmp.path().join("bad.zip").exists());
    }
}
