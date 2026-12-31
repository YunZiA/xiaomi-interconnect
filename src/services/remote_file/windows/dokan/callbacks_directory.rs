//! Dokan 目录枚举与通配符匹配回调。

use std::io;
use std::path::Path;
use std::sync::Arc;

use crate::services::remote_file::backend::{dokan_path_to_remote, RemoteFsMetadata};

use super::DokanContext;

pub fn list_directory(
    context: &Arc<DokanContext>,
    path: &str,
    pattern: Option<&str>,
) -> io::Result<Vec<(String, RemoteFsMetadata)>> {
    let remote_path = dokan_path_to_remote(path)?;
    let entries = context.backend.list_directory(&remote_path)?;
    context
        .attr_cache
        .record_directory_entries(&remote_path, &entries);
    let pattern = pattern.filter(|value| !value.is_empty());
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(name) = Path::new(&entry.path)
            .file_name()
            .and_then(|value| value.to_str())
            .map(str::to_string)
        else {
            continue;
        };
        if let Some(pat) = pattern {
            if !wildcard_match(pat, &name) {
                continue;
            }
        }
        out.push((name, entry));
    }
    Ok(out)
}

/// Dokan 使用不区分大小写的通配符（`*` 与 `?`），覆盖 Explorer `FindFilesWithPattern`。
/// 兼容 Windows 下 `*.*` 匹配所有项（含目录与无扩展名文件）的语义，并按 Unicode 字符匹配 `?`。
pub fn wildcard_match(pattern: &str, name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    if pattern == "*" || pattern == "*.*" {
        return true;
    }
    let pattern: Vec<char> = pattern.to_lowercase().chars().collect();
    let name: Vec<char> = name.to_lowercase().chars().collect();
    let mut p = 0;
    let mut n = 0;
    let mut star = None;
    let mut star_match = 0;
    while n < name.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == name[n]) {
            p += 1;
            n += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            p += 1;
            star_match = n;
        } else if let Some(star_pos) = star {
            p = star_pos + 1;
            star_match += 1;
            n = star_match;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::wildcard_match;

    #[test]
    fn matches_explorer_patterns() {
        assert!(wildcard_match("*.jpg", "PHOTO.JPG"));
        assert!(wildcard_match("a?.txt", "ab.txt"));
        assert!(!wildcard_match("a?.txt", "abc.txt"));
        assert!(wildcard_match("*.*", "Download"));
        assert!(wildcard_match("*.*", "README"));
        assert!(wildcard_match("照片?.jpg", "照片一.jpg"));
        assert!(!wildcard_match("照片?.jpg", "照片一二.jpg"));
    }
}
