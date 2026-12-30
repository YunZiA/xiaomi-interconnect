//! GitHub Releases API 回退时，按安装包文件名合并发布总清单与各平台的校验文件。

use std::collections::HashMap;

use super::{validate_trusted_url, GhAsset};

/// amd64 RPM 有独立的 .rpm.sha256，交叉编译的 RPM 与同架构其他包共用 .sha256。
pub(super) fn sidecar<'a>(assets: &'a [GhAsset], name: &str) -> Option<&'a GhAsset> {
    let exact = format!("{name}.sha256");
    if let Some(file) = assets.iter().find(|a| a.name == exact) {
        return Some(file);
    }
    let stem = [".tar.gz", ".deb", ".rpm", ".AppImage"]
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix))?;
    let shared = format!("{stem}.sha256");
    assets.iter().find(|a| a.name == shared)
}

/// 清单不可用时保留已知摘要。缺少有效摘要的安装包会在下载前被拒绝。
pub(super) async fn load(
    client: &reqwest::Client,
    file: &GhAsset,
    out: &mut HashMap<String, String>,
) {
    let Ok(url) = validate_trusted_url(&file.browser_download_url) else {
        return;
    };
    let Ok(response) = client.get(url).send().await else {
        return;
    };
    if response.status().is_success() && validate_trusted_url(response.url().as_str()).is_ok() {
        if let Ok(text) = response.text().await {
            parse(&file.name, &text, out);
        }
    }
}

fn parse(source: &str, text: &str, out: &mut HashMap<String, String>) {
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        if hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        // 仅含一个摘要的独立文件按去掉 .sha256 的文件名归属，不能借用其他包的摘要。
        let name = match parts.next() {
            Some(file) => Some(file.trim_start_matches('*')),
            None if text.trim() == hash => source.strip_suffix(".sha256"),
            None => None,
        };
        if let Some(name) = name {
            out.entry(name.to_owned())
                .or_insert_with(|| hash.to_ascii_lowercase());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str) -> GhAsset {
        GhAsset {
            name: name.into(),
            browser_download_url: String::new(),
            size: 0,
        }
    }

    #[test]
    fn amd64_rpm_prefers_its_own_checksum_regardless_of_asset_order() {
        let files = [
            file("pkg-linux-amd64.sha256"),
            file("pkg-linux-amd64.rpm.sha256"),
        ];
        let rpm = "pkg-linux-amd64.rpm";
        let source = sidecar(&files, rpm).unwrap();
        assert_eq!(source.name, files[1].name);
        let mut sums = HashMap::new();
        let hash = "a".repeat(64);
        parse(&source.name, &hash, &mut sums);
        assert_eq!(sums.get(rpm), Some(&hash));
    }

    #[test]
    fn shared_checksums_require_the_exact_filename_and_preserve_the_release_digest() {
        let files = [file("pkg-linux-arm64.sha256")];
        let rpm = "pkg-linux-arm64.rpm";
        let source = sidecar(&files, rpm).unwrap();
        let mut sums = HashMap::new();
        let deb_hash = "a".repeat(64);
        let rpm_hash = "b".repeat(64);
        parse(
            &source.name,
            &format!("{deb_hash}  pkg-linux-arm64.deb"),
            &mut sums,
        );
        assert!(!sums.contains_key(rpm));
        parse(&source.name, &format!("{rpm_hash} *{rpm}"), &mut sums);
        assert_eq!(sums.get(rpm), Some(&rpm_hash));

        sums.clear();
        parse("SHA256SUMS.txt", &format!("{rpm_hash}  {rpm}"), &mut sums);
        parse(&source.name, &format!("{deb_hash}  {rpm}"), &mut sums);
        assert_eq!(sums.get(rpm), Some(&rpm_hash));
    }
}
