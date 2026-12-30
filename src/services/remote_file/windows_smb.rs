//! Windows 文件管理直接使用手机协商的 SMB 端口，避免通过命令行传递临时凭据。
use super::{
    RemoteFileCategory, RemoteFileEngineKind, RemoteFileEntry, RemoteFileService,
    RemoteSambaUserInfo,
};
use ::smb::{
    Client, ClientConfig, CreateOptions, DirAccessMask, FileAccessMask, FileAttributes,
    FileCreateArgs, FileDirectoryInformation, FileDispositionInformation, FileRenameInformation,
    GetLen, Resource, ResourceHandle, UncPath,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    io::{self, Write},
    net::{IpAddr, SocketAddr},
    path::Path,
    str::FromStr,
};

/// 每个操作独享客户端，防止端口轮换或身份切换后复用先前的授权。
pub(super) struct Share {
    client: Client,
    root: UncPath,
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !matches!(name, "." | "..")
        && !name.contains(['/', '\\', ':', '*', '?', '\0'])
}

/// 输入已经由业务层归一化，只有列目录可操作共享根。
fn relative(path: &str) -> Result<String> {
    let rel = path
        .strip_prefix("/sdcard/")
        .context("路径不在手机共享中")?;
    ensure!(rel.split('/').all(valid_name), "手机共享路径无效");
    Ok(rel.replace('/', "\\"))
}

fn endpoint(peer: &str, info: &RemoteSambaUserInfo) -> Result<(UncPath, SocketAddr)> {
    let ip: IpAddr = peer.parse().context("文件服务地址无效")?;
    let share = info.effective_share_name();
    ensure!(valid_name(share), "手机共享名称无效");
    let root = UncPath::from_str(&format!(r"\\{ip}\{share}"))?;
    Ok((root, SocketAddr::new(ip, info.effective_port())))
}

impl Share {
    pub(super) fn connect(peer: &str, info: &RemoteSambaUserInfo) -> Result<Self> {
        let (root, address) = endpoint(peer, info)?;
        let client = Client::new(ClientConfig {
            dfs: false,
            ..Default::default()
        });
        // 先在协商端口建连，随后 share_connect 会复用本客户端的同地址连接。
        client
            .connect_to_address(root.server(), address)
            .map_err(|_| anyhow::anyhow!("无法连接手机 SMB 端口"))?;
        let session = Self { client, root };
        session
            .client
            .share_connect(&session.root, &info.user_name, info.password.clone())
            .map_err(|_| anyhow::anyhow!("手机 SMB 共享登录失败"))?;
        Ok(session)
    }

    fn open(&self, path: &str, args: FileCreateArgs) -> Result<Resource> {
        let unc = self.root.clone().with_path(&relative(path)?);
        Ok(self.client.create_file(&unc, &args)?)
    }

    pub(super) fn mkdir(&self, path: &str) -> Result<()> {
        let args = FileCreateArgs::make_create_new(
            FileAttributes::new().with_directory(true),
            CreateOptions::new().with_directory_file(true),
        );
        let dir = self.open(path, args)?;
        dir.as_dir().context("无法创建手机目录")?.close()?;
        Ok(())
    }

    fn change(
        &self,
        path: &str,
        expected_dir: Option<bool>,
        op: impl FnOnce(&ResourceHandle) -> Result<()>,
    ) -> Result<()> {
        let resource = self.open(
            path,
            FileCreateArgs::make_open_existing(FileAccessMask::new().with_delete(true)),
        )?;
        let handle: &ResourceHandle = match &resource {
            Resource::Directory(dir) => dir,
            Resource::File(file) => file,
            _ => bail!("不支持该共享对象"),
        };
        ensure!(
            expected_dir.is_none_or(|dir| resource.is_dir() == dir),
            "手机文件类型已变化"
        );
        op(handle)?;
        handle.close()?;
        Ok(())
    }

    pub(super) fn remove(&self, path: &str, is_dir: bool) -> Result<()> {
        self.change(path, Some(is_dir), |handle| {
            handle.set_info(FileDispositionInformation {
                delete_pending: true.into(),
            })?;
            Ok(())
        })
    }

    pub(super) fn rename(&self, src: &str, dst: &str) -> Result<()> {
        let target = relative(dst)?;
        self.change(src, None, |handle| {
            handle.set_info(FileRenameInformation {
                replace_if_exists: false.into(),
                root_directory: 0,
                file_name: target.as_str().into(),
            })?;
            Ok(())
        })
    }

    pub(super) fn download(&self, path: &str, dest: &Path) -> Result<()> {
        let args =
            FileCreateArgs::make_open_existing(FileAccessMask::new().with_generic_read(true));
        let Resource::File(mut remote) = self.open(path, args)? else {
            bail!("下载目标不是文件")
        };
        let expected = remote.get_len()?;
        let mut temp = tempfile::NamedTempFile::new_in(dest.parent().context("无下载目录")?)?;
        let mut buf = [0u8; 65536];
        let mut offset = 0;
        while offset < expected {
            let limit = (expected - offset).min(buf.len() as u64) as usize;
            let n = io::Read::read(&mut remote, &mut buf[..limit])?;
            ensure!(n != 0, "SMB 下载提前结束");
            temp.write_all(&buf[..n])?;
            offset += n as u64;
        }
        remote.close()?;
        temp.persist_noclobber(dest)?;
        Ok(())
    }

    pub(super) fn upload(&self, path: &str, src: &Path) -> Result<()> {
        let mut local = std::fs::File::open(src)?;
        let args = FileCreateArgs::make_create_new(
            FileAttributes::new().with_archive(true),
            CreateOptions::new().with_non_directory_file(true),
        );
        let Resource::File(mut remote) = self.open(path, args)? else {
            bail!("上传目标不是文件")
        };
        let copied = io::copy(&mut local, &mut remote).and_then(|_| Write::flush(&mut remote));
        if copied.is_err() {
            // 独占新建成功后才可能进入此分支，只撤销本次未完成的上传。
            let _ = remote.set_info(FileDispositionInformation {
                delete_pending: true.into(),
            });
        }
        remote.close()?;
        copied?;
        Ok(())
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        let _ = self.client.close();
    }
}

impl RemoteFileService {
    pub(super) fn list_via_smbclient(
        peer: &str,
        info: &RemoteSambaUserInfo,
        path: &str,
    ) -> Result<Vec<RemoteFileEntry>> {
        let share = Share::connect(peer, info)?;
        let unc = if path == "/sdcard" {
            share.root.clone()
        } else {
            share.root.clone().with_path(&relative(path)?)
        };
        let args = FileCreateArgs::make_open_existing(
            DirAccessMask::new().with_list_directory(true).into(),
        );
        let resource = share.client.create_file(&unc, &args)?;
        let dir = resource.as_dir().context("手机目录不存在")?;
        let mut entries = Vec::new();
        for item in dir.query::<FileDirectoryInformation>("*")? {
            let item = item?;
            let name = item.file_name.to_string();
            if !valid_name(&name) {
                continue;
            }
            let is_dir = item.file_attributes.directory();
            let full = format!("{path}/{name}");
            entries.push(RemoteFileEntry {
                id: full.clone(),
                path: full,
                parent_path: path.into(),
                is_dir,
                size: item.end_of_file,
                modified_at: 0,
                mime_type: if is_dir {
                    "inode/directory".into()
                } else {
                    String::new()
                },
                category: if is_dir {
                    RemoteFileCategory::All
                } else {
                    RemoteFileCategory::infer_from_path_or_mime(&name, "")
                },
                name,
                source_engine: RemoteFileEngineKind::MiDfsSmb,
                mirror_resource_url: None,
                local_cache_path: None,
            });
        }
        dir.close()?;
        Ok(entries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_is_negotiated_separately_from_the_share() {
        let mut info = RemoteSambaUserInfo::default();
        let (base, default) = endpoint("192.0.2.1", &info).unwrap();
        assert_eq!(default.port(), 445);
        info.port = 45678;
        let (root, custom) = endpoint("192.0.2.1", &info).unwrap();
        assert_eq!(root.server(), base.server());
        assert_eq!(root.share(), base.share());
        assert_eq!(custom.port(), 45678);
        info.samba_root = Some("sdcard/other".into());
        assert!(endpoint("192.0.2.1", &info).is_err());
    }

    #[test]
    fn preserves_unicode_and_spaces() {
        assert_eq!(
            relative("/sdcard/Download/图片  01.jpg").unwrap(),
            r"Download\图片  01.jpg"
        );
    }

    #[test]
    fn rejects_root_traversal_and_alternate_streams() {
        for path in [
            "/sdcard",
            "/sdcard/",
            "/sdcard/../a",
            "/sdcard/a//b",
            "/sdcard/a:b",
            "/sdcard/a\\b",
            "/sdcard/*",
            "/other/a",
        ] {
            assert!(relative(path).is_err());
        }
    }
}
