//! Dokan 文件属性缓存、属性查询、磁盘空间与卷信息回调。

use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::host::lock_policy::CacheMutex;
use crate::services::remote_file::backend::{
    dokan_path_to_remote, RemoteFsDiskSpace, RemoteFsMetadata,
};
use crate::services::remote_file::{WINDOWS_EPOCH_DIFF_SECS, WINDOWS_TICK_PER_SEC};

use super::DokanContext;

/// 默认属性缓存存活时间；仅用于复用刚完成目录枚举返回的元数据。
pub const DEFAULT_ATTR_CACHE_TTL: Duration = Duration::from_secs(3);
/// 属性缓存最大条目数，超限时优先淘汰最早写入的条目。
pub const DEFAULT_ATTR_CACHE_CAPACITY: usize = 4096;

struct CachedMetadata {
    metadata: RemoteFsMetadata,
    cached_at: Instant,
}

/// 基于 `CacheMutex` 的短时有界远程文件属性缓存。
///
/// 仅由目录枚举路径填充，在写入、截断、重命名、删除及卸载时失效，避免 Explorer 枚举后重复发起 `stat`。
pub struct MetadataCache {
    ttl: Duration,
    max_entries: usize,
    entries: CacheMutex<HashMap<String, CachedMetadata>>,
}

impl Default for MetadataCache {
    fn default() -> Self {
        Self::new()
    }
}

impl MetadataCache {
    pub fn new() -> Self {
        Self::with_ttl(DEFAULT_ATTR_CACHE_TTL)
    }

    /// 按指定 TTL 构造属性缓存（便于测试验证过期回源）。
    pub fn with_ttl(ttl: Duration) -> Self {
        Self {
            ttl,
            max_entries: DEFAULT_ATTR_CACHE_CAPACITY,
            entries: CacheMutex::new_default("Dokan 文件属性缓存"),
        }
    }

    /// 记录目录枚举返回的完整条目：先清除该目录下旧直属子项及已过期条目，再按容量上限写入最新条目。
    pub fn record_directory_entries(&self, dir_path: &str, entries: &[RemoteFsMetadata]) {
        let dir_key = normalize_cache_key(dir_path);
        let now = Instant::now();
        let mut map = self.entries.lock();
        map.retain(|path, entry| {
            parent_remote_path(path) != Some(dir_key.as_str())
                && now.saturating_duration_since(entry.cached_at) < self.ttl
        });
        if self.max_entries == 0 {
            return;
        }
        let incoming = entries.len().min(self.max_entries);
        if map.len() + incoming > self.max_entries {
            let overflow = map.len() + incoming - self.max_entries;
            if overflow >= map.len() {
                map.clear();
            } else {
                let mut oldest: Vec<(Instant, String)> = map
                    .iter()
                    .map(|(path, entry)| (entry.cached_at, path.clone()))
                    .collect();
                oldest.sort_by_key(|(cached_at, _)| *cached_at);
                for (_, path) in oldest.into_iter().take(overflow) {
                    map.remove(&path);
                }
            }
        }
        for entry in entries.iter().take(self.max_entries) {
            if entry.path.is_empty() {
                continue;
            }
            map.insert(
                normalize_cache_key(&entry.path),
                CachedMetadata {
                    metadata: entry.clone(),
                    cached_at: now,
                },
            );
        }
    }

    /// 查询未过期的缓存属性；若命中条目已过期则自动摘除并返回 `None`。
    pub fn get(&self, remote_path: &str) -> Option<RemoteFsMetadata> {
        let key = normalize_cache_key(remote_path);
        let now = Instant::now();
        let mut map = self.entries.lock();
        let is_fresh = map
            .get(&key)
            .is_some_and(|entry| now.saturating_duration_since(entry.cached_at) < self.ttl);
        if is_fresh {
            map.get(&key).map(|entry| entry.metadata.clone())
        } else {
            map.remove(&key);
            None
        }
    }

    /// 失效指定路径及其父目录的属性缓存。
    pub fn invalidate_path(&self, remote_path: &str) {
        let key = normalize_cache_key(remote_path);
        let mut map = self.entries.lock();
        map.remove(&key);
        if let Some(parent) = parent_remote_path(&key) {
            map.remove(parent);
        }
    }

    /// 失效指定路径、其父目录及所有 `{remote_path}/` 后代路径的属性缓存。
    pub fn invalidate_subtree(&self, remote_path: &str) {
        let key = normalize_cache_key(remote_path);
        let prefix = format!("{key}/");
        let mut map = self.entries.lock();
        map.remove(&key);
        if let Some(parent) = parent_remote_path(&key) {
            map.remove(parent);
        }
        map.retain(|k, _| !k.starts_with(&prefix));
    }

    /// 清空全部属性缓存。
    pub fn clear(&self) {
        self.entries.lock().clear();
    }
}

/// 归一化属性缓存键：去除尾部 `/` 并转为小写，匹配 Windows 大小写不敏感路径语义。
fn normalize_cache_key(remote_path: &str) -> String {
    remote_path.trim_end_matches('/').to_lowercase()
}

fn parent_remote_path(remote_path: &str) -> Option<&str> {
    let (parent, _) = remote_path.rsplit_once('/')?;
    if parent.is_empty() {
        None
    } else {
        Some(parent)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DokanFileInformation {
    pub attributes: u32,
    pub size: u64,
    pub created_time: i64,
    pub accessed_time: i64,
    pub write_time: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DokanDiskSpace {
    pub free_bytes_available: u64,
    pub total_number_of_bytes: u64,
    pub total_number_of_free_bytes: u64,
}

pub fn file_information(
    context: &Arc<DokanContext>,
    path: &str,
) -> io::Result<DokanFileInformation> {
    let remote_path = dokan_path_to_remote(path)?;
    if let Some(metadata) = context.attr_cache.get(&remote_path) {
        return Ok(to_file_information(&metadata));
    }
    let metadata = context.backend.stat(&remote_path)?;
    Ok(to_file_information(&metadata))
}

pub fn disk_space(context: &Arc<DokanContext>) -> io::Result<DokanDiskSpace> {
    let space = context.backend.disk_space()?;
    Ok(to_disk_space(space))
}

pub fn to_file_information(metadata: &RemoteFsMetadata) -> DokanFileInformation {
    let mut attributes = if metadata.is_dir { 0x10 } else { 0x80 };
    if metadata.readonly {
        attributes |= 0x1;
    }
    DokanFileInformation {
        attributes,
        size: metadata.size,
        created_time: to_filetime(metadata.created_at),
        accessed_time: to_filetime(metadata.accessed_at),
        write_time: to_filetime(metadata.modified_at),
    }
}

pub fn to_disk_space(space: RemoteFsDiskSpace) -> DokanDiskSpace {
    DokanDiskSpace {
        free_bytes_available: space.available_bytes,
        total_number_of_bytes: space.total_bytes,
        total_number_of_free_bytes: space.free_bytes,
    }
}

pub fn to_filetime(unix_seconds: i64) -> i64 {
    if unix_seconds <= 0 {
        return 0;
    }
    unix_seconds
        .saturating_add(WINDOWS_EPOCH_DIFF_SECS)
        .saturating_mul(WINDOWS_TICK_PER_SEC)
}
