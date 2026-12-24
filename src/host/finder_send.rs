//! 解析并消费 macOS 访达扩展发起的 `xiaomi-interconnect://mishare-send?manifest=...` 链接。
//!
//! 仅接受来自指定沙盒缓存目录内、格式合法且来源标识匹配的 `.json` 清单文件，
//! 校验后立即删除清单文件并返回去重后的绝对路径列表（fail-closed）。

use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// 访达扩展唤起主应用时使用的自定义 URL Scheme。
pub(crate) const URL_SCHEME: &str = "xiaomi-interconnect";
/// 访达右键互传对应的 URL Host。
pub(crate) const URL_HOST: &str = "mishare-send";
const MANIFEST_QUERY_KEY: &str = "manifest";
/// 访达扩展 Bundle Identifier，同时用于定位沙盒容器与校验清单来源。
pub(crate) const FINDER_SYNC_BUNDLE_ID: &str = "com.xiaomi.interconnect.finder-sync";
const MANIFEST_SUBDIR: &str = "finder-send";
const MANIFEST_VERSION: u32 = 1;
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;

#[derive(Deserialize)]
struct FinderSendManifest {
    version: u32,
    #[serde(rename = "sourceAppBundleID")]
    source_app_bundle_id: String,
    files: Vec<String>,
}

fn default_allowed_manifest_root() -> Option<PathBuf> {
    let base = directories::BaseDirs::new()?;
    Some(
        base.home_dir()
            .join("Library/Containers")
            .join(FINDER_SYNC_BUNDLE_ID)
            .join("Data/Library/Caches")
            .join(MANIFEST_SUBDIR),
    )
}

/// 从 URL 列表中消费全部合法的访达互传清单，按首次出现顺序去重后返回绝对路径列表。
///
/// 若无匹配 URL 或全部 URL 校验失败，返回 `None`。
pub(crate) fn consume_urls(urls: &[String]) -> Option<Vec<PathBuf>> {
    let allowed_root = default_allowed_manifest_root()?;
    consume_urls_with_root(urls, &allowed_root)
}

fn consume_urls_with_root(urls: &[String], allowed_root: &Path) -> Option<Vec<PathBuf>> {
    let mut seen = HashSet::new();
    let mut collected = Vec::new();
    for raw_url in urls {
        let Some(manifest_path) = parse_manifest_path(raw_url) else {
            continue;
        };
        match read_and_remove_manifest(&manifest_path, allowed_root) {
            Ok(paths) => {
                for path in paths {
                    if seen.insert(path.clone()) {
                        collected.push(path);
                    }
                }
            }
            Err(reason) => {
                tracing::warn!(reason, url = %raw_url, "忽略非法的访达互传请求链接");
            }
        }
    }
    (!collected.is_empty()).then_some(collected)
}

/// 解析 `xiaomi-interconnect://mishare-send?manifest=<percent-encoded-path>`。
///
/// 使用 `urlencoding::decode` 直接百分号解码，避免将合法路径中的 `+` 误转为空格。
fn parse_manifest_path(raw_url: &str) -> Option<PathBuf> {
    let without_fragment = raw_url.split('#').next()?;
    let (scheme, rest) = without_fragment.split_once("://")?;
    if !scheme.eq_ignore_ascii_case(URL_SCHEME) {
        return None;
    }
    let (authority_and_path, query) = rest.split_once('?')?;
    let host = authority_and_path.strip_suffix('/').unwrap_or(authority_and_path);
    if !host.eq_ignore_ascii_case(URL_HOST) {
        return None;
    }

    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        if key != MANIFEST_QUERY_KEY || value.is_empty() {
            continue;
        }
        let decoded = urlencoding::decode(value).ok()?;
        let path = PathBuf::from(decoded.as_ref());
        return path.is_absolute().then_some(path);
    }
    None
}

/// 严格校验清单文件位于允许的沙盒缓存目录内并满足体积与格式约束，读取后立即删除。
fn read_and_remove_manifest(manifest_path: &Path, allowed_root: &Path) -> Result<Vec<PathBuf>, &'static str> {
    let canonical_root = std::fs::canonicalize(allowed_root).map_err(|_| "manifest_root_unavailable")?;
    let canonical_manifest = std::fs::canonicalize(manifest_path).map_err(|_| "manifest_not_found")?;
    if !canonical_manifest.starts_with(&canonical_root) {
        return Err("manifest_outside_allowed_root");
    }
    if canonical_manifest.extension() != Some(OsStr::new("json")) {
        return Err("manifest_invalid_extension");
    }
    let metadata = std::fs::metadata(&canonical_manifest).map_err(|_| "manifest_stat_failed")?;
    if !metadata.is_file() {
        return Err("manifest_not_regular_file");
    }
    if metadata.len() > MAX_MANIFEST_BYTES {
        return Err("manifest_too_large");
    }

    let content = std::fs::read_to_string(&canonical_manifest).map_err(|_| "manifest_read_failed")?;
    let _ = std::fs::remove_file(&canonical_manifest);

    let manifest: FinderSendManifest =
        serde_json::from_str(&content).map_err(|_| "manifest_invalid_json")?;
    if manifest.version != MANIFEST_VERSION {
        return Err("manifest_unsupported_version");
    }
    if manifest.source_app_bundle_id != FINDER_SYNC_BUNDLE_ID {
        return Err("manifest_invalid_source_bundle");
    }

    let mut seen = HashSet::new();
    let mut paths = Vec::new();
    for raw in manifest.files {
        if raw.is_empty() {
            continue;
        }
        let path = PathBuf::from(raw);
        if path.is_absolute() && seen.insert(path.clone()) {
            paths.push(path);
        }
    }
    if paths.is_empty() {
        return Err("manifest_empty_files");
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn make_temp_dir(prefix: &str) -> PathBuf {
        let hex = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let dir = PathBuf::from(format!("/tmp/{prefix}-{hex}"));
        std::fs::create_dir_all(&dir).expect("创建访达清单测试目录");
        dir
    }

    fn build_url(manifest_path: &Path) -> String {
        let raw_path = manifest_path.to_string_lossy();
        let encoded = urlencoding::encode(&raw_path);
        format!("{URL_SCHEME}://{URL_HOST}?{MANIFEST_QUERY_KEY}={encoded}")
    }

    fn write_manifest(path: &Path, version: u32, bundle_id: &str, files: &[&str]) {
        let body = serde_json::json!({
            "version": version,
            "createdAtISO8601": "2026-12-24T12:00:00Z",
            "sourceAppBundleID": bundle_id,
            "files": files,
        });
        std::fs::write(path, serde_json::to_vec(&body).unwrap()).expect("写入测试清单");
    }

    #[test]
    fn consumes_valid_manifest_preserves_special_chars_dedups_and_deletes_once() {
        let root = make_temp_dir("xi-finder-ok");
        let manifest_path = root.join("测试 清单+1.json");
        let file_a = "/tmp/demo dir/图+片 1.png";
        let file_b = "/tmp/demo dir/文档.pdf";
        write_manifest(
            &manifest_path,
            MANIFEST_VERSION,
            FINDER_SYNC_BUNDLE_ID,
            &[file_a, file_b, file_a, "relative/ignored.txt", ""],
        );
        let url = build_url(&manifest_path);
        // 显式保留字面量 `+`，验证不会被错误解码为空格。
        let url_with_literal_plus = url.replace("%2B", "+");

        let consumed = consume_urls_with_root(&[url_with_literal_plus.clone()], &root)
            .expect("合法清单应被成功消费");
        assert_eq!(consumed, vec![PathBuf::from(file_a), PathBuf::from(file_b)]);
        assert!(!manifest_path.exists(), "消费后应立即删除清单文件");
        assert!(
            consume_urls_with_root(&[url_with_literal_plus], &root).is_none(),
            "二次消费同一清单必须返回 None"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_invalid_urls_and_untrusted_manifests() {
        let root = make_temp_dir("xi-finder-sec");
        let outside = make_temp_dir("xi-finder-out");

        // 错误 scheme / host / 缺失参数
        let valid_inside = root.join("valid.json");
        write_manifest(
            &valid_inside,
            MANIFEST_VERSION,
            FINDER_SYNC_BUNDLE_ID,
            &["/tmp/a.txt"],
        );
        assert!(consume_urls_with_root(&[format!("other://mishare-send?manifest={}", valid_inside.display())], &root).is_none());
        assert!(consume_urls_with_root(&[format!("{URL_SCHEME}://other?manifest={}", valid_inside.display())], &root).is_none());
        assert!(consume_urls_with_root(&[format!("{URL_SCHEME}://{URL_HOST}?foo=bar")], &root).is_none());
        assert!(valid_inside.exists(), "不匹配的 URL 不得消费或删除合法清单");

        // 路径穿越
        let outside_manifest = outside.join("escape.json");
        write_manifest(
            &outside_manifest,
            MANIFEST_VERSION,
            FINDER_SYNC_BUNDLE_ID,
            &["/tmp/escape.txt"],
        );
        let traversal_path = root.join("..").join(outside.file_name().unwrap()).join("escape.json");
        assert!(consume_urls_with_root(&[build_url(&traversal_path)], &root).is_none());
        assert!(outside_manifest.exists());

        // 符号链接逃逸
        #[cfg(unix)]
        {
            let link_path = root.join("symlink.json");
            std::os::unix::fs::symlink(&outside_manifest, &link_path).expect("创建逃逸符号链接");
            assert!(consume_urls_with_root(&[build_url(&link_path)], &root).is_none());
            assert!(outside_manifest.exists());
        }

        // 非 .json 扩展名
        let txt_path = root.join("bad.txt");
        write_manifest(&txt_path, MANIFEST_VERSION, FINDER_SYNC_BUNDLE_ID, &["/tmp/a.txt"]);
        assert!(consume_urls_with_root(&[build_url(&txt_path)], &root).is_none());
        assert!(txt_path.exists());

        // 错误来源 Bundle ID
        let bad_bundle = root.join("bad-bundle.json");
        write_manifest(&bad_bundle, MANIFEST_VERSION, "com.example.other", &["/tmp/a.txt"]);
        assert!(consume_urls_with_root(&[build_url(&bad_bundle)], &root).is_none());

        // 错误版本
        let bad_version = root.join("bad-version.json");
        write_manifest(&bad_version, 2, FINDER_SYNC_BUNDLE_ID, &["/tmp/a.txt"]);
        assert!(consume_urls_with_root(&[build_url(&bad_version)], &root).is_none());

        // 超出体积上限
        let oversized = root.join("oversized.json");
        {
            let mut file = std::fs::File::create(&oversized).expect("创建超大测试清单");
            let buf = vec![b' '; (MAX_MANIFEST_BYTES + 16) as usize];
            file.write_all(&buf).expect("写入超大内容");
        }
        assert!(consume_urls_with_root(&[build_url(&oversized)], &root).is_none());
        assert!(oversized.exists(), "超大文件应在读取前被拒绝且不误删");

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
