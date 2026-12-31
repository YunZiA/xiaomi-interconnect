//! Windows 端唯一原生 SMB2/3 数据面后端（基于 `smb = "=0.10.2"`）。
//!
//! 同时服务于应用内文件管理（目录浏览、分类扫描、新建目录、删除、重命名、上传、下载）
//! 以及 Windows Dokan 2 虚拟盘（随机偏移读写、截断、属性与容量查询），避免维护两套
//! SMB 逻辑或经由命令行暴露临时共享凭据。

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::str::FromStr;
use std::sync::{Arc, Condvar};

use ::smb::{
    binrw_util::file_time::FileTime, Client, ClientConfig, CreateDisposition, CreateOptions,
    DirAccessMask, File, FileAccessMask, FileAttributes, FileBasicInformation, FileCreateArgs,
    FileDirectoryInformation, FileDispositionInformation, FileEndOfFileInformation,
    FileFsFullSizeInformation, FileFsSizeInformation, FileRenameInformation, GetLen, ReadAt,
    Resource, ResourceHandle, Status, UncPath, WriteAt,
};

use crate::host::lock_policy::CriticalMutex;

use super::backend::{
    filetime_ticks_to_unix_secs, remote_path_to_smb_relative, validate_remote_path,
    validate_smb_share_segment, RemoteFsBackend, RemoteFsDiskSpace, RemoteFsFile, RemoteFsMetadata,
    RemoteFsOpenOptions,
};
use super::{RemoteFileService, RemoteSambaUserInfo};

/// 单次 SMB2 读/写请求的安全块长上限（64 KiB），兼顾手机 `smbd` 协商上限与单请求 1 credit 配额。
const SMB_MAX_IO_CHUNK_BYTES: usize = 64 * 1024;

enum ClientSlot {
    Idle,
    Connecting,
    Ready(Arc<Client>),
    Closed,
}

/// 锁外建连期间的异常回退守卫：若建连失败或发生 panic，释放 `Connecting` 占位并唤醒等待线程。
struct ConnectResetGuard<'a> {
    backend: &'a WindowsSmbBackend,
    armed: bool,
}

impl<'a> ConnectResetGuard<'a> {
    fn new(backend: &'a WindowsSmbBackend) -> Self {
        Self {
            backend,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ConnectResetGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(mut slot) = self.backend.client.lock() {
            if matches!(*slot, ClientSlot::Connecting) {
                *slot = ClientSlot::Idle;
            }
            self.backend.connect_cv.notify_all();
        }
    }
}

/// Windows 原生 SMB2 后端：按固定凭据快照懒建连并复用会话，遇到传输断链自动重连一次。
pub(crate) struct WindowsSmbBackend {
    peer_ip: String,
    samba: RemoteSambaUserInfo,
    root: UncPath,
    address: SocketAddr,
    client: CriticalMutex<ClientSlot>,
    connect_cv: Condvar,
}

impl WindowsSmbBackend {
    pub(crate) fn new(peer_ip: &str, samba: RemoteSambaUserInfo) -> io::Result<Self> {
        let (root, address) = resolve_endpoint(peer_ip, &samba)?;
        Ok(Self {
            peer_ip: peer_ip.trim().to_string(),
            samba,
            root,
            address,
            client: CriticalMutex::new(ClientSlot::Idle, "Windows 原生 SMB2 会话"),
            connect_cv: Condvar::new(),
        })
    }

    /// 校验当前缓存后端是否仍对应同一目标地址、端口与共享凭据快照。
    pub(crate) fn matches(&self, peer_ip: &str, samba: &RemoteSambaUserInfo) -> bool {
        self.peer_ip == peer_ip.trim() && self.samba == *samba
    }

    fn connect_client(&self) -> ::smb::Result<Arc<Client>> {
        let client = Client::new(ClientConfig {
            dfs: false,
            ..Default::default()
        });
        // 先绑定协商后的动态端口，再让 share_connect 复用同一底层连接。
        client.connect_to_address(self.root.server(), self.address)?;
        client.share_connect(
            &self.root,
            &self.samba.user_name,
            self.samba.password.clone(),
        )?;
        Ok(Arc::new(client))
    }

    /// 以锁外 singleflight 方式获取或建立 SMB2 客户端，避免 TCP/NTLM 握手长时间持有互斥锁。
    fn acquire_client(&self) -> io::Result<Arc<Client>> {
        let mut slot = self
            .client
            .lock()
            .map_err(|err| io::Error::other(err.to_string()))?;
        loop {
            match &*slot {
                ClientSlot::Ready(existing) => return Ok(Arc::clone(existing)),
                ClientSlot::Closed => {
                    return Err(io::Error::new(
                        io::ErrorKind::NotConnected,
                        "Windows 原生 SMB2 会话已关闭",
                    ));
                }
                ClientSlot::Connecting => {
                    slot = self.connect_cv.wait(slot).map_err(|_| {
                        io::Error::other("状态锁已毒化，拒绝操作：Windows 原生 SMB2 会话")
                    })?;
                }
                ClientSlot::Idle => {
                    *slot = ClientSlot::Connecting;
                    break;
                }
            }
        }
        drop(slot);

        let mut reset_guard = ConnectResetGuard::new(self);
        let fresh = self
            .connect_client()
            .map_err(|err| map_smb_error(err, &self.samba.password))?;

        let mut slot = self
            .client
            .lock()
            .map_err(|err| io::Error::other(err.to_string()))?;
        let outcome = match &*slot {
            ClientSlot::Connecting | ClientSlot::Idle => {
                *slot = ClientSlot::Ready(Arc::clone(&fresh));
                reset_guard.disarm();
                self.connect_cv.notify_all();
                Ok((Arc::clone(&fresh), None))
            }
            ClientSlot::Ready(existing) => {
                let existing = Arc::clone(existing);
                reset_guard.disarm();
                self.connect_cv.notify_all();
                Ok((existing, Some(fresh)))
            }
            ClientSlot::Closed => {
                reset_guard.disarm();
                self.connect_cv.notify_all();
                Err((
                    io::Error::new(
                        io::ErrorKind::NotConnected,
                        "Windows 原生 SMB2 会话已关闭",
                    ),
                    fresh,
                ))
            }
        };
        drop(slot);

        match outcome {
            Ok((client, extra)) => {
                if let Some(extra) = extra {
                    let _ = extra.close();
                }
                Ok(client)
            }
            Err((err, unused)) => {
                let _ = unused.close();
                Err(err)
            }
        }
    }

    fn invalidate_client(&self, stale: &Arc<Client>) {
        let old = if let Ok(mut slot) = self.client.lock() {
            let matches_stale = matches!(
                &*slot,
                ClientSlot::Ready(current) if Arc::ptr_eq(current, stale)
            );
            if matches_stale {
                let prev = std::mem::replace(&mut *slot, ClientSlot::Idle);
                if let ClientSlot::Ready(old) = prev {
                    Some(old)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        // 在锁外关闭失效会话，避免断链清理阻塞其他线程。
        if let Some(old) = old {
            let _ = old.close();
        }
    }

    fn with_client<T>(&self, op: impl Fn(&Arc<Client>) -> ::smb::Result<T>) -> io::Result<T> {
        let client = self.acquire_client()?;
        match op(&client) {
            Ok(value) => Ok(value),
            Err(err) if is_connection_error(&err) => {
                self.invalidate_client(&client);
                let retry_client = self.acquire_client()?;
                op(&retry_client).map_err(|retry_err| map_smb_error(retry_err, &self.samba.password))
            }
            Err(err) => Err(map_smb_error(err, &self.samba.password)),
        }
    }

    fn unc_for_path(&self, path: &str, allow_root: bool) -> io::Result<UncPath> {
        let relative = remote_path_to_smb_relative(path, allow_root)?;
        if relative.is_empty() {
            Ok(self.root.clone())
        } else {
            Ok(self.root.clone().with_path(&relative))
        }
    }
}

impl Drop for WindowsSmbBackend {
    fn drop(&mut self) {
        let mut existing = None;
        self.client.teardown(|slot| {
            let prev = std::mem::replace(slot, ClientSlot::Closed);
            if let ClientSlot::Ready(client) = prev {
                existing = Some(client);
            }
            self.connect_cv.notify_all();
        });
        if let Some(client) = existing {
            let _ = client.close();
        }
    }
}

struct WindowsSmbFile {
    client: Arc<Client>,
    unc: UncPath,
    file: Option<File>,
    initial_eof: u64,
    tracked_eof: u64,
    max_read_chunk: usize,
    max_write_chunk: usize,
    read_access: bool,
    write_access: bool,
    delete_on_close: bool,
    secret: String,
}

impl WindowsSmbFile {
    fn active_file(&self) -> io::Result<&File> {
        self.file
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "SMB 文件句柄已关闭"))
    }

    /// `smb 0.10.2` 的 `File::read_block` 会用打开时快照的 `end_of_file` 截断读请求。
    /// 若同一句柄经写入扩容后，本次读取区间跨越了旧 `initial_eof` 并落入新增区间，重开句柄刷新长度。
    fn refresh_eof_if_extended(&mut self, offset: u64, len: usize) -> io::Result<()> {
        let read_end = offset.saturating_add(len as u64);
        if self.tracked_eof <= self.initial_eof
            || read_end <= self.initial_eof
            || offset >= self.tracked_eof
        {
            return Ok(());
        }
        if let Some(old) = self.file.take() {
            let _ = old.flush();
            let _ = old.close();
        }
        let mut mask = FileAccessMask::new();
        if self.read_access || !self.write_access {
            mask = mask.with_generic_read(true);
        }
        if self.write_access {
            mask = mask.with_generic_write(true);
        }
        if self.delete_on_close {
            mask = mask.with_delete(true);
        }
        let args = FileCreateArgs {
            disposition: CreateDisposition::Open,
            attributes: FileAttributes::new().with_archive(true),
            options: CreateOptions::new().with_non_directory_file(true),
            desired_access: mask,
        };
        let resource = self
            .client
            .create_file(&self.unc, &args)
            .map_err(|err| map_smb_error(err, &self.secret))?;
        match resource {
            Resource::File(file) => {
                let len = file.get_len().unwrap_or(self.tracked_eof);
                self.initial_eof = len;
                self.tracked_eof = self.tracked_eof.max(len);
                self.file = Some(file);
                Ok(())
            }
            other => {
                close_resource(other);
                Err(io::Error::new(
                    io::ErrorKind::IsADirectory,
                    "重开 SMB 文件句柄时目标类型已变化",
                ))
            }
        }
    }
}

impl Drop for WindowsSmbFile {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            if self.delete_on_close {
                let _ = file.set_info(FileDispositionInformation {
                    delete_pending: true.into(),
                });
            }
            // `smb 0.10.2` 在 `multi_threaded` 模式下不会在 Drop 中发送 SMB CLOSE，必须显式关闭。
            let _ = file.close();
        }
    }
}

impl RemoteFsFile for WindowsSmbFile {
    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        self.refresh_eof_if_extended(offset, buffer.len())?;
        let max_chunk = self.max_read_chunk.max(1);
        let file = self.active_file()?;
        let mut total = 0usize;
        while total < buffer.len() {
            let chunk_end = (total + max_chunk).min(buffer.len());
            let chunk_offset = offset
                .checked_add(total as u64)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "读取偏移溢出"))?;
            match ReadAt::read_at(file, &mut buffer[total..chunk_end], chunk_offset) {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(err) if is_smb_eof_error(&err) => break,
                Err(err) => return Err(map_smb_error(err, &self.secret)),
            }
        }
        Ok(total)
    }

    fn write_at(&mut self, offset: u64, buffer: &[u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let max_chunk = self.max_write_chunk.max(1);
        let mut total = 0usize;
        while total < buffer.len() {
            let chunk_end = (total + max_chunk).min(buffer.len());
            let chunk_offset = offset
                .checked_add(total as u64)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "写入偏移溢出"))?;
            let written = {
                let file = self.active_file()?;
                WriteAt::write_at(file, &buffer[total..chunk_end], chunk_offset)
                    .map_err(|err| map_smb_error(err, &self.secret))?
            };
            if written == 0 {
                break;
            }
            total += written;
            self.tracked_eof = self
                .tracked_eof
                .max(chunk_offset.saturating_add(written as u64));
        }
        Ok(total)
    }

    fn flush(&mut self) -> io::Result<()> {
        let file = self.active_file()?;
        file.flush()
    }

    fn set_len(&mut self, length: u64) -> io::Result<()> {
        let file = self.active_file()?;
        file.set_info(FileEndOfFileInformation {
            end_of_file: length,
        })
        .map_err(|err| map_smb_error(err, &self.secret))?;
        self.tracked_eof = length;
        self.initial_eof = self.initial_eof.min(length);
        Ok(())
    }

    fn len(&self) -> io::Result<u64> {
        Ok(self.tracked_eof)
    }

    fn mark_delete_on_close(&mut self) -> io::Result<()> {
        let file = self.active_file()?;
        file.set_info(FileDispositionInformation {
            delete_pending: true.into(),
        })
        .map_err(|err| map_smb_error(err, &self.secret))?;
        self.delete_on_close = true;
        Ok(())
    }
}

impl RemoteFsBackend for WindowsSmbBackend {
    fn stat(&self, path: &str) -> io::Result<RemoteFsMetadata> {
        let valid = validate_remote_path(path, true)?;
        let unc = self.unc_for_path(&valid, true)?;
        self.with_client(|client| {
            let args = FileCreateArgs::make_open_existing(
                FileAccessMask::new().with_file_read_attributes(true),
            );
            let resource = client.create_file(&unc, &args)?;
            let is_dir = resource.is_dir();
            let size = match &resource {
                Resource::File(file) => file.get_len().unwrap_or(0),
                _ => 0,
            };
            let handle = resource_handle(&resource);
            let (readonly, created_at, modified_at, accessed_at) = match handle {
                Some(h) => match h.query_info::<FileBasicInformation>() {
                    Ok(basic) => (
                        basic.file_attributes.readonly(),
                        filetime_ticks_to_unix_secs(*basic.creation_time),
                        filetime_ticks_to_unix_secs(*basic.last_write_time),
                        filetime_ticks_to_unix_secs(*basic.last_access_time),
                    ),
                    Err(_) => (
                        false,
                        filetime_ticks_to_unix_secs(*FileTime::from(h.created())),
                        filetime_ticks_to_unix_secs(*FileTime::from(h.modified())),
                        0,
                    ),
                },
                None => (false, 0, 0, 0),
            };
            close_resource(resource);
            Ok(RemoteFsMetadata {
                path: valid.clone(),
                is_dir,
                size,
                readonly,
                created_at,
                modified_at,
                accessed_at,
                mime_type: if is_dir {
                    "inode/directory".to_string()
                } else {
                    String::new()
                },
            })
        })
    }

    fn list_directory(&self, path: &str) -> io::Result<Vec<RemoteFsMetadata>> {
        let valid = validate_remote_path(path, true)?;
        let unc = self.unc_for_path(&valid, true)?;
        self.with_client(|client| {
            let args = FileCreateArgs::make_open_existing(
                DirAccessMask::new().with_list_directory(true).into(),
            );
            let resource = client.create_file(&unc, &args)?;
            let Resource::Directory(dir) = resource else {
                close_resource(resource);
                return Err(::smb::Error::InvalidArgument("目标路径不是目录".into()));
            };
            let mut entries = Vec::new();
            let query_result: ::smb::Result<()> = (|| {
                for item in dir.query::<FileDirectoryInformation>("*")? {
                    let item = item?;
                    let name = item.file_name.to_string();
                    if !validate_smb_share_segment(&name) {
                        continue;
                    }
                    let is_dir = item.file_attributes.directory();
                    let child = format!("{valid}/{name}");
                    entries.push(RemoteFsMetadata {
                        path: child,
                        is_dir,
                        size: if is_dir { 0 } else { item.end_of_file },
                        readonly: item.file_attributes.readonly(),
                        created_at: filetime_ticks_to_unix_secs(*item.creation_time),
                        modified_at: filetime_ticks_to_unix_secs(*item.last_write_time),
                        accessed_at: filetime_ticks_to_unix_secs(*item.last_access_time),
                        mime_type: if is_dir {
                            "inode/directory".to_string()
                        } else {
                            String::new()
                        },
                    });
                }
                Ok(())
            })();
            let _ = dir.close();
            query_result?;
            entries.sort_by(|a, b| {
                b.is_dir
                    .cmp(&a.is_dir)
                    .then_with(|| a.path.to_lowercase().cmp(&b.path.to_lowercase()))
            });
            Ok(entries)
        })
    }

    fn open(&self, path: &str, options: RemoteFsOpenOptions) -> io::Result<Box<dyn RemoteFsFile>> {
        let unc = self.unc_for_path(path, false)?;
        let disposition = if options.create_new {
            CreateDisposition::Create
        } else if options.create && options.truncate {
            CreateDisposition::OverwriteIf
        } else if options.create {
            CreateDisposition::OpenIf
        } else if options.truncate {
            CreateDisposition::Overwrite
        } else {
            CreateDisposition::Open
        };
        let read_access = options.read || !options.write;
        let write_access = options.write || options.truncate || options.create || options.create_new;
        let mut mask = FileAccessMask::new();
        if read_access {
            mask = mask.with_generic_read(true);
        }
        if write_access {
            mask = mask.with_generic_write(true);
        }
        if options.delete_on_close || options.create_new {
            mask = mask.with_delete(true);
        }
        let args = FileCreateArgs {
            disposition,
            attributes: FileAttributes::new().with_archive(true),
            options: CreateOptions::new().with_non_directory_file(true),
            desired_access: mask,
        };
        let (client, resource) = self.with_client(|client| {
            let resource = client.create_file(&unc, &args)?;
            Ok((Arc::clone(client), resource))
        })?;
        match resource {
            Resource::File(file) => {
                let len = file.get_len().unwrap_or(0);
                let (max_read_chunk, max_write_chunk) =
                    negotiated_io_chunks(&client, self.address.ip());
                Ok(Box::new(WindowsSmbFile {
                    client,
                    unc,
                    file: Some(file),
                    initial_eof: len,
                    tracked_eof: len,
                    max_read_chunk,
                    max_write_chunk,
                    read_access,
                    write_access,
                    delete_on_close: options.delete_on_close,
                    secret: self.samba.password.clone(),
                }))
            }
            other => {
                close_resource(other);
                Err(io::Error::new(
                    io::ErrorKind::IsADirectory,
                    "目标路径是目录，不能按文件打开",
                ))
            }
        }
    }

    fn create_directory(&self, path: &str) -> io::Result<()> {
        let unc = self.unc_for_path(path, false)?;
        self.with_client(|client| {
            let args = FileCreateArgs::make_create_new(
                FileAttributes::new().with_directory(true),
                CreateOptions::new().with_directory_file(true),
            );
            let resource = client.create_file(&unc, &args)?;
            let is_dir = resource.is_dir();
            close_resource(resource);
            if !is_dir {
                return Err(::smb::Error::InvalidState("创建结果不是目录".into()));
            }
            Ok(())
        })
    }

    fn delete(&self, path: &str, is_dir: bool) -> io::Result<()> {
        let unc = self.unc_for_path(path, false)?;
        self.with_client(|client| {
            let args = FileCreateArgs::make_open_existing(FileAccessMask::new().with_delete(true));
            let resource = client.create_file(&unc, &args)?;
            if resource.is_dir() != is_dir {
                let actual_dir = resource.is_dir();
                close_resource(resource);
                return Err(::smb::Error::IoError(io::Error::new(
                    if actual_dir {
                        io::ErrorKind::IsADirectory
                    } else {
                        io::ErrorKind::NotADirectory
                    },
                    "手机文件类型已变化",
                )));
            }
            let set_res = match resource_handle(&resource) {
                Some(handle) => handle.set_info(FileDispositionInformation {
                    delete_pending: true.into(),
                }),
                None => Err(::smb::Error::UnsupportedOperation("不支持该共享对象".into())),
            };
            close_resource(resource);
            set_res
        })
    }

    fn rename(&self, from: &str, to: &str, replace_existing: bool) -> io::Result<()> {
        let src_unc = self.unc_for_path(from, false)?;
        let target_rel = remote_path_to_smb_relative(to, false)?;
        self.with_client(|client| {
            let args = FileCreateArgs::make_open_existing(FileAccessMask::new().with_delete(true));
            let resource = client.create_file(&src_unc, &args)?;
            let rename_res = match resource_handle(&resource) {
                Some(handle) => handle.set_info(FileRenameInformation {
                    replace_if_exists: replace_existing.into(),
                    root_directory: 0,
                    file_name: target_rel.as_str().into(),
                }),
                None => Err(::smb::Error::UnsupportedOperation("不支持该共享对象".into())),
            };
            close_resource(resource);
            rename_res
        })
    }

    fn disk_space(&self) -> io::Result<RemoteFsDiskSpace> {
        self.with_client(|client| {
            let args = FileCreateArgs::make_open_existing(
                FileAccessMask::new().with_file_read_attributes(true),
            );
            let resource = client.create_file(&self.root, &args)?;
            let space = match resource_handle(&resource) {
                Some(handle) => match handle.query_fs_info::<FileFsFullSizeInformation>() {
                    Ok(info) => {
                        let unit = u64::from(info.sectors_per_allocation_unit)
                            .saturating_mul(u64::from(info.bytes_per_sector));
                        RemoteFsDiskSpace {
                            total_bytes: info.total_allocation_units.saturating_mul(unit),
                            free_bytes: info
                                .actual_available_allocation_units
                                .saturating_mul(unit),
                            available_bytes: info
                                .caller_available_allocation_units
                                .saturating_mul(unit),
                        }
                    }
                    Err(_) => match handle.query_fs_info::<FileFsSizeInformation>() {
                        Ok(info) => {
                            let unit = u64::from(info.sectors_per_allocation_unit)
                                .saturating_mul(u64::from(info.bytes_per_sector));
                            let free = info.available_allocation_units.saturating_mul(unit);
                            RemoteFsDiskSpace {
                                total_bytes: info.total_allocation_units.saturating_mul(unit),
                                free_bytes: free,
                                available_bytes: free,
                            }
                        }
                        Err(_) => RemoteFsDiskSpace::default(),
                    },
                },
                None => RemoteFsDiskSpace::default(),
            };
            close_resource(resource);
            Ok(space)
        })
    }
}

fn resolve_endpoint(peer: &str, info: &RemoteSambaUserInfo) -> io::Result<(UncPath, SocketAddr)> {
    let ip: IpAddr = peer.trim().parse().map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidInput, "手机 SMB 文件服务地址无效")
    })?;
    let share = info.effective_share_name();
    if !validate_smb_share_segment(share) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "手机 SMB 共享名称无效",
        ));
    }
    let root = UncPath::from_str(&format!(r"\\{ip}\{share}"))
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?;
    Ok((root, SocketAddr::new(ip, info.effective_port())))
}

fn resource_handle(resource: &Resource) -> Option<&ResourceHandle> {
    match resource {
        Resource::File(file) => Some(file),
        Resource::Directory(dir) => Some(dir),
        Resource::Pipe(pipe) => Some(pipe),
    }
}

fn close_resource(resource: Resource) {
    match resource {
        Resource::File(file) => {
            let _ = file.close();
        }
        Resource::Directory(dir) => {
            let _ = dir.close();
        }
        Resource::Pipe(pipe) => {
            let _ = pipe.close();
        }
    }
}

fn negotiated_io_chunks(client: &Client, ip: IpAddr) -> (usize, usize) {
    let negotiated = client.get_connection_ip(ip).ok().and_then(|conn| {
        conn.conn_info().map(|info| {
            (
                info.negotiation.max_read_size as usize,
                info.negotiation.max_write_size as usize,
            )
        })
    });
    clamp_smb_io_chunks(negotiated)
}

fn clamp_smb_io_chunks(negotiated: Option<(usize, usize)>) -> (usize, usize) {
    match negotiated {
        Some((max_read, max_write)) => (
            if max_read == 0 {
                SMB_MAX_IO_CHUNK_BYTES
            } else {
                max_read.min(SMB_MAX_IO_CHUNK_BYTES)
            },
            if max_write == 0 {
                SMB_MAX_IO_CHUNK_BYTES
            } else {
                max_write.min(SMB_MAX_IO_CHUNK_BYTES)
            },
        ),
        None => (SMB_MAX_IO_CHUNK_BYTES, SMB_MAX_IO_CHUNK_BYTES),
    }
}

fn is_smb_eof_error(err: &::smb::Error) -> bool {
    match err {
        ::smb::Error::ReceivedErrorMessage(status, _)
        | ::smb::Error::UnexpectedMessageStatus(status) => {
            Status::try_from(*status).ok() == Some(Status::EndOfFile)
        }
        // `smb 0.10.2` 的 `File::read_block` 会把底层 SMB 错误字符串化包装为 `IoError`。
        ::smb::Error::IoError(inner) => {
            let msg = inner.to_string().to_ascii_lowercase();
            msg.contains("end of file")
                || msg.contains("endoffile")
                || msg.contains("0xc0000011")
        }
        _ => false,
    }
}

fn is_connection_error(err: &::smb::Error) -> bool {
    match err {
        ::smb::Error::ConnectionStopped | ::smb::Error::TransportError(_) => true,
        ::smb::Error::ReceivedErrorMessage(status, _)
        | ::smb::Error::UnexpectedMessageStatus(status) => matches!(
            Status::try_from(*status).ok(),
            Some(
                Status::NetworkSessionExpired
                    | Status::UserSessionDeleted
                    | Status::NetworkNameDeleted
                    | Status::SmbBadTid
                    | Status::SmbBadUid
            )
        ),
        _ => false,
    }
}

/// 将 `smb::Error` 无损转换为带精确 `io::ErrorKind` 的脱敏错误。
pub(crate) fn map_smb_error(err: ::smb::Error, secret: &str) -> io::Error {
    let msg = RemoteFileService::redact_mount_secret(&err.to_string(), secret);
    match &err {
        ::smb::Error::ReceivedErrorMessage(status, _)
        | ::smb::Error::UnexpectedMessageStatus(status) => {
            let kind = match Status::try_from(*status).ok() {
                Some(Status::ObjectNameNotFound | Status::ObjectPathNotFound) => {
                    io::ErrorKind::NotFound
                }
                Some(Status::ObjectNameCollision) => io::ErrorKind::AlreadyExists,
                Some(
                    Status::AccessDenied | Status::LogonFailure | Status::SharingViolation,
                ) => io::ErrorKind::PermissionDenied,
                Some(Status::FileIsADirectory) => io::ErrorKind::IsADirectory,
                Some(Status::DirectoryNotEmpty) => io::ErrorKind::DirectoryNotEmpty,
                Some(Status::InvalidParameter | Status::ObjectNameInvalid) => {
                    io::ErrorKind::InvalidInput
                }
                Some(
                    Status::NotSupported
                    | Status::NotImplemented
                    | Status::DeviceFeatureNotSupported,
                ) => io::ErrorKind::Unsupported,
                Some(Status::IoTimeout) => io::ErrorKind::TimedOut,
                _ => io::ErrorKind::Other,
            };
            io::Error::new(kind, msg)
        }
        ::smb::Error::NotFound(_) => io::Error::new(io::ErrorKind::NotFound, msg),
        ::smb::Error::MissingPermissions(_) => io::Error::new(io::ErrorKind::PermissionDenied, msg),
        ::smb::Error::InvalidArgument(_) => io::Error::new(io::ErrorKind::InvalidInput, msg),
        ::smb::Error::UnsupportedOperation(_) => io::Error::new(io::ErrorKind::Unsupported, msg),
        ::smb::Error::OperationTimeout(_, _) => io::Error::new(io::ErrorKind::TimedOut, msg),
        ::smb::Error::IoError(inner) => io::Error::new(inner.kind(), msg),
        _ => io::Error::other(msg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_is_negotiated_separately_from_share_and_invalid_share_is_rejected() {
        let mut info = RemoteSambaUserInfo::default();
        let (base, default) = resolve_endpoint("192.0.2.1", &info).unwrap();
        assert_eq!(default.port(), 445);
        info.port = 45678;
        let (root, custom) = resolve_endpoint("192.0.2.1", &info).unwrap();
        assert_eq!(root.server(), base.server());
        assert_eq!(root.share(), base.share());
        assert_eq!(custom.port(), 45678);
        info.samba_root = Some("sdcard/other".into());
        assert!(resolve_endpoint("192.0.2.1", &info).is_err());
    }

    #[test]
    fn maps_ntstatus_to_io_error_kinds_and_redacts_secret() {
        let collision = map_smb_error(
            ::smb::Error::UnexpectedMessageStatus(Status::U32_OBJECT_NAME_COLLISION),
            "demo_secret",
        );
        assert_eq!(collision.kind(), io::ErrorKind::AlreadyExists);

        let not_found = map_smb_error(
            ::smb::Error::UnexpectedMessageStatus(Status::U32_OBJECT_NAME_NOT_FOUND),
            "demo_secret",
        );
        assert_eq!(not_found.kind(), io::ErrorKind::NotFound);

        let not_empty = map_smb_error(
            ::smb::Error::UnexpectedMessageStatus(Status::U32_DIRECTORY_NOT_EMPTY),
            "demo_secret",
        );
        assert_eq!(not_empty.kind(), io::ErrorKind::DirectoryNotEmpty);

        let redacted = map_smb_error(
            ::smb::Error::InvalidMessage("token=demo_secret failed".into()),
            "demo_secret",
        );
        assert!(!redacted.to_string().contains("demo_secret"));
        assert!(redacted.to_string().contains("***"));
    }

    #[test]
    fn clamps_smb_io_chunks_and_detects_eof_errors() {
        assert_eq!(
            clamp_smb_io_chunks(None),
            (SMB_MAX_IO_CHUNK_BYTES, SMB_MAX_IO_CHUNK_BYTES)
        );
        assert_eq!(
            clamp_smb_io_chunks(Some((1_048_576, 32_768))),
            (SMB_MAX_IO_CHUNK_BYTES, 32_768)
        );
        assert_eq!(
            clamp_smb_io_chunks(Some((0, 0))),
            (SMB_MAX_IO_CHUNK_BYTES, SMB_MAX_IO_CHUNK_BYTES)
        );
        assert!(is_smb_eof_error(&::smb::Error::UnexpectedMessageStatus(
            Status::U32_END_OF_FILE
        )));
        assert!(is_smb_eof_error(&::smb::Error::IoError(io::Error::other(
            "Received error status: End of File (0xc0000011)"
        ))));
    }
}
