//! 远程文件统一数据面契约、路径校验、文件传输辅助与本地挂载后端。
//!
//! 所有远程文件数据面操作（应用内浏览/传输以及 Windows Dokan 虚拟盘）统一经由
//! `RemoteFsBackend` 与 `RemoteFsFile` 执行，使用 `std::io::Result` 无损保留底层
//! 错误类别（如 `NotFound`、`AlreadyExists`、`DirectoryNotEmpty`、`PermissionDenied`）。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{ensure, Context, Result};

use super::rename::rename_exclusive;
use super::{
    RemoteFileCategory, RemoteFileEngineKind, RemoteFileEntry, RemoteFileService,
    WINDOWS_EPOCH_DIFF_SECS, WINDOWS_TICK_PER_SEC,
};

/// 远程文件或目录的属性快照。时间字段统一为 Unix 秒，`0` 表示后端未提供该属性。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RemoteFsMetadata {
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub readonly: bool,
    pub created_at: i64,
    pub modified_at: i64,
    pub accessed_at: i64,
    pub mime_type: String,
}

impl RemoteFsMetadata {
    /// 将后端元数据投影为应用层文件列表条目。
    pub(crate) fn to_entry(&self) -> RemoteFileEntry {
        let name = Path::new(&self.path)
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("sdcard")
            .to_string();
        RemoteFileEntry {
            id: self.path.clone(),
            name,
            parent_path: RemoteFileService::parent_remote_path(&self.path),
            path: self.path.clone(),
            is_dir: self.is_dir,
            size: if self.is_dir { 0 } else { self.size },
            modified_at: self.modified_at,
            mime_type: if self.is_dir {
                "inode/directory".to_string()
            } else {
                self.mime_type.clone()
            },
            category: if self.is_dir {
                RemoteFileCategory::All
            } else {
                RemoteFileCategory::infer_from_path_or_mime(&self.path, &self.mime_type)
            },
            source_engine: RemoteFileEngineKind::MiDfsSmb,
            mirror_resource_url: None,
            local_cache_path: None,
        }
    }
}

/// 打开远程文件时使用的访问与创建语义。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RemoteFsOpenOptions {
    pub read: bool,
    pub write: bool,
    pub create: bool,
    /// 为 `true` 时执行独占新建（对应 `FILE_CREATE` / `O_CREAT | O_EXCL`），目标已存在则返回 `AlreadyExists`。
    pub create_new: bool,
    pub truncate: bool,
    pub delete_on_close: bool,
}

impl RemoteFsOpenOptions {
    pub(crate) fn read_only() -> Self {
        Self {
            read: true,
            ..Self::default()
        }
    }
}

/// 远程共享容量信息。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RemoteFsDiskSpace {
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub available_bytes: u64,
}

/// 已打开的远程文件句柄，支持随机偏移读写、刷新、截断及关闭时原子撤销删除。
#[allow(dead_code)]
pub(crate) trait RemoteFsFile: Send {
    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<usize>;
    fn write_at(&mut self, offset: u64, buffer: &[u8]) -> io::Result<usize>;
    fn flush(&mut self) -> io::Result<()>;
    fn set_len(&mut self, length: u64) -> io::Result<()>;
    fn len(&self) -> io::Result<u64>;
    /// 标记当前打开的文件在关闭时删除（用于上传中断回滚或 Dokan DeleteOnClose）。
    fn mark_delete_on_close(&mut self) -> io::Result<()>;
}

/// 远程文件统一数据面契约，由应用内操作与 Windows Dokan 虚拟盘共同消费。
#[allow(dead_code)]
pub(crate) trait RemoteFsBackend: Send + Sync {
    fn stat(&self, path: &str) -> io::Result<RemoteFsMetadata>;
    fn list_directory(&self, path: &str) -> io::Result<Vec<RemoteFsMetadata>>;
    fn open(&self, path: &str, options: RemoteFsOpenOptions) -> io::Result<Box<dyn RemoteFsFile>>;
    fn create_directory(&self, path: &str) -> io::Result<()>;
    /// 删除单个文件或空目录；非空目录必须返回 `io::ErrorKind::DirectoryNotEmpty`。
    fn delete(&self, path: &str, is_dir: bool) -> io::Result<()>;
    /// 重命名或移动；当 `replace_existing` 为 `false` 且目标已存在时必须返回 `io::ErrorKind::AlreadyExists`。
    fn rename(&self, from: &str, to: &str, replace_existing: bool) -> io::Result<()>;
    fn disk_space(&self) -> io::Result<RemoteFsDiskSpace>;
}

/// 校验单个 SMB 共享名或路径段，拒绝空段、相对导航、Windows ADS 备用流、通配符与控制字符。
pub(crate) fn validate_smb_share_segment(name: &str) -> bool {
    !name.is_empty()
        && !matches!(name, "." | "..")
        && !name
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '\0'))
}

/// 严格校验已规范化的远端路径：仅允许 `/sdcard`（当 `allow_root` 为真）或 `/sdcard/<rel>`。
pub(crate) fn validate_remote_path(path: &str, allow_root: bool) -> io::Result<String> {
    if path == "/sdcard" {
        if allow_root {
            return Ok("/sdcard".to_string());
        }
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "不能直接修改或删除共享根目录",
        ));
    }
    let Some(rel) = path.strip_prefix("/sdcard/") else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "路径不在手机共享目录中",
        ));
    };
    if rel.is_empty() || !rel.split('/').all(validate_smb_share_segment) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "手机共享路径包含非法段或不支持字符",
        ));
    }
    Ok(path.to_string())
}

/// 将规范化的 `/sdcard/...` 路径转为 SMB 相对路径（反斜杠分隔），保留中文与连续空格。
pub(crate) fn remote_path_to_smb_relative(path: &str, allow_root: bool) -> io::Result<String> {
    let valid = validate_remote_path(path, allow_root)?;
    if valid == "/sdcard" {
        return Ok(String::new());
    }
    Ok(valid
        .strip_prefix("/sdcard/")
        .unwrap_or_default()
        .replace('/', "\\"))
}

/// 将 Dokan 传入的盘内相对路径（如 `\`、`\Download\a.txt`）映射为统一的 `/sdcard` 绝对远程路径。
#[allow(dead_code)]
pub(crate) fn dokan_path_to_remote(path: &str) -> io::Result<String> {
    let normalized = path.trim().replace('\\', "/");
    let trimmed = normalized.trim_matches('/');
    if trimmed.is_empty() {
        return Ok("/sdcard".to_string());
    }
    let mut parts = Vec::new();
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "远程路径不能包含父目录导航",
            ));
        }
        if !validate_smb_share_segment(segment) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "远程路径包含不支持的字符",
            ));
        }
        parts.push(segment);
    }
    if parts.is_empty() {
        Ok("/sdcard".to_string())
    } else {
        Ok(format!("/sdcard/{}", parts.join("/")))
    }
}

/// 将 Windows FILETIME（1601-01-01 起的 100ns 计数）转换为 Unix 秒时间戳。
#[allow(dead_code)]
pub(crate) fn filetime_ticks_to_unix_secs(ticks_100ns: u64) -> i64 {
    if ticks_100ns == 0 {
        return 0;
    }
    let secs_since_1601 = (ticks_100ns / WINDOWS_TICK_PER_SEC as u64) as i64;
    secs_since_1601
        .saturating_sub(WINDOWS_EPOCH_DIFF_SECS)
        .max(0)
}

/// 经由统一后端分块下载远端文件到目标路径（临时文件写入 + 原子落盘，避免中断残留半截文件）。
#[allow(dead_code)]
pub(crate) fn download_file_to_path(
    backend: &dyn RemoteFsBackend,
    remote_path: &str,
    dest: &Path,
) -> io::Result<()> {
    let mut remote = backend.open(remote_path, RemoteFsOpenOptions::read_only())?;
    let expected = remote.len()?;
    let parent = dest.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "下载目标缺少父目录")
    })?;
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    let mut buf = [0u8; 65_536];
    let mut offset = 0u64;
    while offset < expected {
        let limit = (expected - offset).min(buf.len() as u64) as usize;
        let read_len = remote.read_at(offset, &mut buf[..limit])?;
        if read_len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "SMB 文件下载提前结束",
            ));
        }
        temp.write_all(&buf[..read_len])?;
        offset += read_len as u64;
    }
    temp.flush()?;
    drop(remote);
    temp.persist(dest).map_err(|err| err.error)?;
    Ok(())
}

/// 经由统一后端独占新建并分块上传本地文件；中途失败或身份切换时自动撤销未完成的远端文件。
#[allow(dead_code)]
pub(crate) fn upload_file_from_path(
    backend: &dyn RemoteFsBackend,
    local_src: &Path,
    remote_path: &str,
    is_current: impl Fn() -> bool,
) -> Result<()> {
    let mut local = File::open(local_src).context("无法打开待上传的本地文件")?;
    ensure!(is_current(), "上传所属身份已变化");
    let mut remote = backend.open(
        remote_path,
        RemoteFsOpenOptions {
            read: false,
            write: true,
            create: true,
            create_new: true,
            truncate: false,
            delete_on_close: false,
        },
    )?;

    let mut buf = [0u8; 65_536];
    let mut offset = 0u64;
    let transfer_result: Result<()> = (|| {
        loop {
            ensure!(is_current(), "上传所属身份已变化");
            let read_len = local.read(&mut buf)?;
            if read_len == 0 {
                break;
            }
            let mut written = 0usize;
            while written < read_len {
                ensure!(is_current(), "上传所属身份已变化");
                let chunk = remote.write_at(offset + written as u64, &buf[written..read_len])?;
                ensure!(chunk > 0, "远端 SMB 文件写入返回 0 字节");
                written += chunk;
            }
            offset += read_len as u64;
        }
        remote.flush()?;
        Ok(())
    })();

    if transfer_result.is_err() {
        // 仅在本次独占新建成功后才会进入回滚分支，撤销未完成上传。
        let _ = remote.mark_delete_on_close();
    }
    drop(remote);
    transfer_result
}

/// 应用内删除辅助：先尝试直接删除，遇到非空目录时按深度优先递归清理子项后再删除目录本身。
#[allow(dead_code)]
pub(crate) fn delete_tree(
    backend: &dyn RemoteFsBackend,
    remote_path: &str,
    is_dir: bool,
) -> io::Result<()> {
    if !is_dir {
        return backend.delete(remote_path, false);
    }
    match backend.delete(remote_path, true) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::DirectoryNotEmpty => {
            for child in backend.list_directory(remote_path)? {
                delete_tree(backend, &child.path, child.is_dir)?;
            }
            backend.delete(remote_path, true)
        }
        Err(err) => Err(err),
    }
}

fn system_time_to_unix_secs(time: io::Result<std::time::SystemTime>) -> i64 {
    time.ok()
        .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
        .map(|value| value.as_secs() as i64)
        .unwrap_or(0)
}

fn metadata_from_fs(path: String, metadata: &fs::Metadata) -> RemoteFsMetadata {
    let is_dir = metadata.is_dir();
    RemoteFsMetadata {
        path,
        is_dir,
        size: if is_dir { 0 } else { metadata.len() },
        readonly: metadata.permissions().readonly(),
        created_at: system_time_to_unix_secs(metadata.created()),
        modified_at: system_time_to_unix_secs(metadata.modified()),
        accessed_at: system_time_to_unix_secs(metadata.accessed()),
        mime_type: if is_dir {
            "inode/directory".to_string()
        } else {
            String::new()
        },
    }
}

/// 将本地目录暴露为 `RemoteFsBackend`，用于跨平台确定性测试与本地挂载路径适配。
#[allow(dead_code)]
pub(crate) struct LocalMountBackend {
    root: PathBuf,
}

#[allow(dead_code)]
impl LocalMountBackend {
    pub(crate) fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn local_path(&self, path: &str, allow_root: bool) -> io::Result<PathBuf> {
        let valid = validate_remote_path(path, allow_root)?;
        let relative = valid
            .strip_prefix("/sdcard")
            .unwrap_or_default()
            .trim_start_matches('/');
        let target = if relative.is_empty() {
            self.root.clone()
        } else {
            self.root.join(relative)
        };
        if target
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "远程路径越过共享根目录",
            ));
        }
        Ok(target)
    }
}

struct LocalMountFile {
    file: Option<File>,
    path: PathBuf,
    delete_on_close: bool,
}

impl Drop for LocalMountFile {
    fn drop(&mut self) {
        // 先关闭文件句柄再删除，保证 Windows 下 delete_on_close 不会因句柄占用失败。
        self.file.take();
        if self.delete_on_close {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl RemoteFsFile for LocalMountFile {
    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "文件句柄已关闭"))?;
        file.seek(SeekFrom::Start(offset))?;
        file.read(buffer)
    }

    fn write_at(&mut self, offset: u64, buffer: &[u8]) -> io::Result<usize> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "文件句柄已关闭"))?;
        file.seek(SeekFrom::Start(offset))?;
        file.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "文件句柄已关闭"))?;
        file.sync_all()
    }

    fn set_len(&mut self, length: u64) -> io::Result<()> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "文件句柄已关闭"))?;
        file.set_len(length)
    }

    fn len(&self) -> io::Result<u64> {
        let file = self
            .file
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "文件句柄已关闭"))?;
        Ok(file.metadata()?.len())
    }

    fn mark_delete_on_close(&mut self) -> io::Result<()> {
        self.delete_on_close = true;
        Ok(())
    }
}

impl RemoteFsBackend for LocalMountBackend {
    fn stat(&self, path: &str) -> io::Result<RemoteFsMetadata> {
        let valid = validate_remote_path(path, true)?;
        let metadata = fs::metadata(self.local_path(&valid, true)?)?;
        Ok(metadata_from_fs(valid, &metadata))
    }

    fn list_directory(&self, path: &str) -> io::Result<Vec<RemoteFsMetadata>> {
        let valid = validate_remote_path(path, true)?;
        let mut entries = Vec::new();
        for entry in fs::read_dir(self.local_path(&valid, true)?)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            if !validate_smb_share_segment(&name) || name.starts_with('.') {
                continue;
            }
            let child = format!("{valid}/{name}");
            entries.push(metadata_from_fs(child, &entry.metadata()?));
        }
        entries.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.path.to_lowercase().cmp(&b.path.to_lowercase()))
        });
        Ok(entries)
    }

    fn open(&self, path: &str, options: RemoteFsOpenOptions) -> io::Result<Box<dyn RemoteFsFile>> {
        let target = self.local_path(path, false)?;
        let mut open = OpenOptions::new();
        open.read(options.read || !options.write)
            .write(options.write || options.create || options.create_new || options.truncate)
            .truncate(options.truncate);
        if options.create_new {
            open.create_new(true);
        } else {
            open.create(options.create);
        }
        let file = open.open(&target)?;
        if file.metadata()?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                "目录不能按文件句柄打开",
            ));
        }
        Ok(Box::new(LocalMountFile {
            file: Some(file),
            path: target,
            delete_on_close: options.delete_on_close,
        }))
    }

    fn create_directory(&self, path: &str) -> io::Result<()> {
        fs::create_dir(self.local_path(path, false)?)
    }

    fn delete(&self, path: &str, is_dir: bool) -> io::Result<()> {
        let target = self.local_path(path, false)?;
        if is_dir {
            fs::remove_dir(target)
        } else {
            fs::remove_file(target)
        }
    }

    fn rename(&self, from: &str, to: &str, replace_existing: bool) -> io::Result<()> {
        let src = self.local_path(from, false)?;
        let dst = self.local_path(to, false)?;
        if replace_existing {
            fs::rename(src, dst)
        } else {
            rename_exclusive(&src, &dst)
        }
    }

    fn disk_space(&self) -> io::Result<RemoteFsDiskSpace> {
        Ok(RemoteFsDiskSpace::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn smb_relative_preserves_unicode_and_spaces_and_rejects_unsafe_paths() {
        assert_eq!(
            remote_path_to_smb_relative("/sdcard/Download/图片  01.jpg", false).unwrap(),
            r"Download\图片  01.jpg"
        );
        assert_eq!(remote_path_to_smb_relative("/sdcard", true).unwrap(), "");
        for invalid in [
            "/sdcard",
            "/sdcard/",
            "/sdcard/../a",
            "/sdcard/a//b",
            "/sdcard/a:b",
            "/sdcard/a\\b",
            "/sdcard/*",
            "/sdcard/?",
            "/other/a",
        ] {
            assert!(
                remote_path_to_smb_relative(invalid, false).is_err(),
                "非法路径不应通过校验: {invalid}"
            );
        }
    }

    #[test]
    fn dokan_paths_map_into_sdcard_namespace_and_reject_traversal() {
        assert_eq!(dokan_path_to_remote("\\").unwrap(), "/sdcard");
        assert_eq!(dokan_path_to_remote("/").unwrap(), "/sdcard");
        assert_eq!(dokan_path_to_remote("").unwrap(), "/sdcard");
        assert_eq!(
            dokan_path_to_remote(r"\Download\图片  01.jpg").unwrap(),
            "/sdcard/Download/图片  01.jpg"
        );
        assert_eq!(
            dokan_path_to_remote(r"\..\secret")
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            dokan_path_to_remote(r"\file.txt:stream")
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn filetime_ticks_convert_to_unix_seconds() {
        assert_eq!(filetime_ticks_to_unix_secs(0), 0);
        // 1970-01-01 00:00:00 UTC -> 0；2025-01-01 00:00:00 UTC -> 1735689600
        assert_eq!(
            filetime_ticks_to_unix_secs((WINDOWS_EPOCH_DIFF_SECS as u64) * 10_000_000),
            0
        );
        assert_eq!(
            filetime_ticks_to_unix_secs(
                ((WINDOWS_EPOCH_DIFF_SECS + 1_735_689_600) as u64) * 10_000_000
            ),
            1_735_689_600
        );
    }

    #[test]
    fn local_backend_supports_random_io_strict_delete_rename_and_transfer_rollback() {
        let root = tempfile::tempdir().unwrap();
        let backend = LocalMountBackend::new(root.path());

        backend.create_directory("/sdcard/Docs").unwrap();
        let mut handle = backend
            .open(
                "/sdcard/Docs/note.txt",
                RemoteFsOpenOptions {
                    read: true,
                    write: true,
                    create: true,
                    create_new: true,
                    truncate: false,
                    delete_on_close: false,
                },
            )
            .unwrap();
        assert_eq!(handle.write_at(0, b"abcdef").unwrap(), 6);
        handle.flush().unwrap();
        let mut slice = [0u8; 2];
        assert_eq!(handle.read_at(3, &mut slice).unwrap(), 2);
        assert_eq!(&slice, b"de");
        handle.set_len(4).unwrap();
        assert_eq!(handle.len().unwrap(), 4);
        drop(handle);

        // 重命名无覆盖冲突必须返回 AlreadyExists
        fs::write(root.path().join("Docs/existing.txt"), b"keep").unwrap();
        assert_eq!(
            backend
                .rename("/sdcard/Docs/note.txt", "/sdcard/Docs/existing.txt", false)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );

        // 非空目录直接 delete 必须返回 DirectoryNotEmpty，delete_tree 则递归删除成功
        assert_eq!(
            backend.delete("/sdcard/Docs", true).unwrap_err().kind(),
            io::ErrorKind::DirectoryNotEmpty
        );

        // 下载到本地文件（含覆盖已存在同名文件）
        let dl_dir = tempfile::tempdir().unwrap();
        let dl_file = dl_dir.path().join("note.txt");
        fs::write(&dl_file, b"old").unwrap();
        download_file_to_path(&backend, "/sdcard/Docs/note.txt", &dl_file).unwrap();
        assert_eq!(fs::read(&dl_file).unwrap(), b"abcd");

        // 上传中途取消必须回滚远端未完成文件
        let src_file = dl_dir.path().join("big.bin");
        fs::write(&src_file, vec![0x5Au8; 131_072]).unwrap();
        let calls = AtomicBool::new(true);
        let err = upload_file_from_path(&backend, &src_file, "/sdcard/Docs/big.bin", || {
            calls.swap(false, Ordering::SeqCst)
        });
        assert!(err.is_err());
        assert!(!root.path().join("Docs/big.bin").exists());

        // 递归删除非空目录
        delete_tree(&backend, "/sdcard/Docs", true).unwrap();
        assert!(!root.path().join("Docs").exists());
    }
}
