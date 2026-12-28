//! 跨平台本地 IPC 传输层。
//!
//! 统一封装用户独占的本地连接监听与拨号能力：
//! - Unix（Linux / macOS）：使用 `<data_dir>/daemon.sock` 的 Unix Domain Socket，
//!   绑定后设置 `0o600` 权限，并在 `accept` 时强制校验对端 `uid == geteuid()`。
//! - Windows：使用按当前用户 SID 与规范化 `data_dir` 派生名称的 Named Pipe，
//!   通过 SDDL DACL 仅授权当前用户完全访问并拒绝远程客户端。

use std::io;
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf, ReadHalf, WriteHalf};

/// 拆分后的 IPC 异步读半部。
pub(crate) type IpcReadHalf = ReadHalf<IpcStream>;

/// 拆分后的 IPC 异步写半部。
pub(crate) type IpcWriteHalf = WriteHalf<IpcStream>;

/// 跨平台本地 IPC 监听器。
pub(crate) struct IpcListener {
    #[cfg(unix)]
    inner: unix::UnixIpcListener,
    #[cfg(windows)]
    inner: windows_pipe::WindowsIpcListener,
}

impl IpcListener {
    /// 在指定数据目录对应的本地端点上绑定 IPC 监听器。
    pub(crate) fn bind(data_dir: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        {
            Ok(Self {
                inner: unix::UnixIpcListener::bind(data_dir)?,
            })
        }
        #[cfg(windows)]
        {
            Ok(Self {
                inner: windows_pipe::WindowsIpcListener::bind(data_dir)?,
            })
        }
    }

    /// 接受下一条已通过本机同用户校验的 IPC 客户端连接。
    ///
    /// 该方法具备取消安全性，可直接用于 `tokio::select!` 主循环。
    pub(crate) async fn accept(&mut self) -> io::Result<IpcStream> {
        self.inner.accept().await
    }
}

/// 跨平台全双工本地 IPC 字节流。
pub(crate) struct IpcStream {
    #[cfg(unix)]
    inner: tokio::net::UnixStream,
    #[cfg(windows)]
    inner: windows_pipe::WindowsIpcStream,
}

impl IpcStream {
    /// 连接到指定数据目录对应的本地 IPC 守护进程端点。
    pub(crate) async fn connect(data_dir: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        {
            unix::connect(data_dir).await
        }
        #[cfg(windows)]
        {
            windows_pipe::connect(data_dir).await
        }
    }

    /// 将字节流拆分为可并发使用的读半部与写半部。
    pub(crate) fn into_split(self) -> (IpcReadHalf, IpcWriteHalf) {
        tokio::io::split(self)
    }
}

impl AsyncRead for IpcStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for IpcStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

#[cfg(unix)]
#[cfg_attr(not(test), allow(unused_imports))]
pub(crate) use unix::daemon_socket_path;

#[cfg(windows)]
pub(crate) use windows_pipe::daemon_pipe_name;

#[cfg(unix)]
mod unix {
    use std::fs::{self, Permissions};
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};

    use sha2::{Digest, Sha256};
    use tokio::net::{UnixListener, UnixStream};

    use super::IpcStream;

    /// Unix `sockaddr_un.sun_path` 在 macOS 上限为 104 字节，保留安全余量限制在 96 字节以内。
    const UNIX_SUN_PATH_SAFE_MAX: usize = 96;

    fn normalize_unix_dir(data_dir: &Path) -> String {
        let resolved = fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
        let text = resolved.to_string_lossy();
        let trimmed = text.trim_end_matches('/');
        if trimmed.is_empty() {
            "/".to_string()
        } else {
            trimmed.to_string()
        }
    }

    fn fallback_tmp_dir(euid: u32) -> PathBuf {
        PathBuf::from(format!("/tmp/xi-{euid}"))
    }

    /// 校验回退目录 `/tmp/xi-<euid>` 非符号链接且归属当前用户，防 `/tmp` 符号链接劫持（fail-closed）。
    fn ensure_safe_fallback_dir(dir: &Path, euid: u32, create: bool) -> io::Result<()> {
        match fs::symlink_metadata(dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() || meta.uid() != euid
                {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("IPC 回退目录归属或类型不安全: {}", dir.display()),
                    ));
                }
                if create {
                    fs::set_permissions(dir, Permissions::from_mode(0o700))?;
                }
                Ok(())
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if !create {
                    return Err(err);
                }
                match fs::create_dir(dir) {
                    Ok(()) => {}
                    Err(create_err) if create_err.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(create_err) => return Err(create_err),
                }
                let meta = fs::symlink_metadata(dir)?;
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() || meta.uid() != euid
                {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("IPC 回退目录创建后校验失败: {}", dir.display()),
                    ));
                }
                fs::set_permissions(dir, Permissions::from_mode(0o700))?;
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    /// 返回 Unix 平台守护进程监听的本地套接字路径。
    ///
    /// 若 `<data_dir>/daemon.sock` 未超过 `sun_path` 安全上限（96 字节），直接返回；
    /// 否则确定性回退至当前用户专属短路径（Linux 优先 `XDG_RUNTIME_DIR`，其余回退 `/tmp/xi-<euid>/<hash16>.sock`）。
    pub(crate) fn daemon_socket_path(data_dir: &Path) -> PathBuf {
        let direct = data_dir.join("daemon.sock");
        if direct.as_os_str().as_bytes().len() < UNIX_SUN_PATH_SAFE_MAX {
            return direct;
        }

        // SAFETY: `libc::geteuid` 为无前置条件的只读 POSIX 系统调用，线程安全且无内存安全风险。
        let euid = unsafe { libc::geteuid() };
        let normalized = normalize_unix_dir(data_dir);
        let mut hasher = Sha256::new();
        hasher.update(euid.to_string().as_bytes());
        hasher.update(b"\0");
        hasher.update(normalized.as_bytes());
        let digest = hasher.finalize();
        let hash16 = hex::encode(&digest[..8]);

        #[cfg(target_os = "linux")]
        if let Some(xdg_runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
            let xdg_dir = PathBuf::from(xdg_runtime);
            if let Ok(meta) = fs::symlink_metadata(&xdg_dir) {
                if !meta.file_type().is_symlink()
                    && meta.file_type().is_dir()
                    && meta.uid() == euid
                {
                    let candidate = xdg_dir.join(format!("xi-{hash16}.sock"));
                    if candidate.as_os_str().as_bytes().len() < UNIX_SUN_PATH_SAFE_MAX {
                        return candidate;
                    }
                }
            }
        }

        fallback_tmp_dir(euid).join(format!("{hash16}.sock"))
    }

    pub(super) struct UnixIpcListener {
        listener: UnixListener,
        socket_path: PathBuf,
    }

    impl UnixIpcListener {
        pub(super) fn bind(data_dir: &Path) -> io::Result<Self> {
            // 先确保 `data_dir` 存在，使 `daemon_socket_path` 中的 `canonicalize` 与后续客户端一致。
            fs::create_dir_all(data_dir)?;
            let socket_path = daemon_socket_path(data_dir);
            // SAFETY: `libc::geteuid` 为无前置条件的只读 POSIX 系统调用，线程安全且无内存安全风险。
            let euid = unsafe { libc::geteuid() };
            let fallback_dir = fallback_tmp_dir(euid);

            if socket_path.parent() == Some(fallback_dir.as_path()) {
                ensure_safe_fallback_dir(&fallback_dir, euid, true)?;
            } else if let Some(parent) = socket_path.parent() {
                fs::create_dir_all(parent)?;
            }

            // 清理此前异常退出遗留的旧 socket 文件，避免误删普通文件或目录。
            match fs::symlink_metadata(&socket_path) {
                Ok(meta) => {
                    if meta.file_type().is_socket() {
                        match fs::remove_file(&socket_path) {
                            Ok(()) => {}
                            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                            Err(err) => return Err(err),
                        }
                    } else {
                        return Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            format!("IPC 路径已存在且非套接字文件: {}", socket_path.display()),
                        ));
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }

            let listener = UnixListener::bind(&socket_path)?;
            if let Err(err) = fs::set_permissions(&socket_path, Permissions::from_mode(0o600)) {
                let _ = fs::remove_file(&socket_path);
                return Err(err);
            }

            Ok(Self {
                listener,
                socket_path,
            })
        }

        pub(super) async fn accept(&mut self) -> io::Result<IpcStream> {
            loop {
                let (stream, _addr) = self.listener.accept().await?;
                let cred = match stream.peer_cred() {
                    Ok(cred) => cred,
                    Err(err) => {
                        tracing::warn!(error = %err, "IPC 拒绝连接：读取对端进程凭据失败");
                        drop(stream);
                        continue;
                    }
                };

                // 强制校验对端有效用户 ID 与当前守护进程一致，阻断跨用户访问。
                // SAFETY: `libc::geteuid` 为无前置条件的只读 POSIX 系统调用，线程安全且无内存安全风险。
                let expected_uid = unsafe { libc::geteuid() };
                if cred.uid() != expected_uid {
                    tracing::warn!(
                        peer_uid = cred.uid(),
                        expected_uid,
                        "IPC 拒绝跨用户连接：对端 UID 与当前进程不匹配"
                    );
                    drop(stream);
                    continue;
                }

                return Ok(IpcStream { inner: stream });
            }
        }
    }

    impl Drop for UnixIpcListener {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_file(&self.socket_path) {
                if err.kind() != io::ErrorKind::NotFound {
                    tracing::debug!(
                        path = %self.socket_path.display(),
                        error = %err,
                        "清理 IPC Unix 套接字文件失败"
                    );
                }
            }
        }
    }

    pub(super) async fn connect(data_dir: &Path) -> io::Result<IpcStream> {
        let socket_path = daemon_socket_path(data_dir);
        // SAFETY: `libc::geteuid` 为无前置条件的只读 POSIX 系统调用，线程安全且无内存安全风险。
        let euid = unsafe { libc::geteuid() };
        let fallback_dir = fallback_tmp_dir(euid);
        if socket_path.parent() == Some(fallback_dir.as_path()) {
            ensure_safe_fallback_dir(&fallback_dir, euid, false)?;
        }
        let stream = UnixStream::connect(&socket_path).await?;
        Ok(IpcStream { inner: stream })
    }
}

#[cfg(windows)]
mod windows_pipe {
    use std::ffi::c_void;
    use std::io;
    use std::mem::{self, size_of};
    use std::path::Path;
    use std::pin::Pin;
    use std::sync::OnceLock;
    use std::task::{Context, Poll};
    use std::time::Duration;

    use sha2::{Digest, Sha256};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
    };
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_INSUFFICIENT_BUFFER, ERROR_PIPE_BUSY, HANDLE, HLOCAL, LocalFree,
    };
    use windows::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows::Win32::Security::{
        GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
        TokenUser,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows::core::{PCWSTR, PWSTR};

    use super::IpcStream;

    const PIPE_BUSY_MAX_RETRIES: usize = 20;
    const PIPE_BUSY_RETRY_DELAY: Duration = Duration::from_millis(15);

    struct HandleGuard(HANDLE);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` 由 `HandleGuard` 独占所有权且已判非无效，仅在 `Drop` 中关闭一次。
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
    }

    struct LocalAllocGuard(*mut c_void);

    impl Drop for LocalAllocGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` 由 Win32 `LocalAlloc` 系列 API 分配并由 `LocalAllocGuard` 独占所有权，此处仅释放一次。
                unsafe {
                    let _ = LocalFree(Some(HLOCAL(self.0)));
                }
            }
        }
    }

    /// 返回 Windows 平台守护进程监听的命名管道完整路径。
    ///
    /// 管道名称由当前用户 SID 与规范化后的 `data_dir` 拼接哈希生成，
    /// 既隔离不同本地用户，也隔离并发测试使用的临时数据目录。
    pub(crate) fn daemon_pipe_name(data_dir: &Path) -> String {
        let user_sid = cached_current_user_sid()
            .unwrap_or_else(|_| std::env::var("USERNAME").unwrap_or_default());
        format_pipe_name(&user_sid, &normalize_data_dir(data_dir))
    }

    fn format_pipe_name(user_sid: &str, normalized_dir: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(user_sid.as_bytes());
        hasher.update(b"\0");
        hasher.update(normalized_dir.as_bytes());
        let digest = hasher.finalize();
        let hex_prefix = hex::encode(&digest[..8]);
        format!(r"\\.\pipe\xiaomi-interconnect-{hex_prefix}")
    }

    fn normalize_data_dir(data_dir: &Path) -> String {
        let resolved = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
        resolved
            .to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    }

    fn cached_current_user_sid() -> io::Result<String> {
        static SID_CACHE: OnceLock<String> = OnceLock::new();
        if let Some(sid) = SID_CACHE.get() {
            return Ok(sid.clone());
        }
        let sid = query_current_user_sid()?;
        let _ = SID_CACHE.set(sid.clone());
        Ok(sid)
    }

    fn query_current_user_sid() -> io::Result<String> {
        let mut token_handle = HANDLE::default();
        // SAFETY: `GetCurrentProcess()` 返回当前进程伪句柄，`&mut token_handle` 为有效输出指针；成功返回的令牌立即交由 `HandleGuard` 管理。
        unsafe {
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token_handle)
                .map_err(|err| io::Error::other(format!("OpenProcessToken 失败: {err}")))?;
        }
        let _token_guard = HandleGuard(token_handle);

        let mut required_len = 0u32;
        // SAFETY: 首段调用传入 `None` 缓冲区仅探测 `TokenUser` 所需字节长度，`token_handle` 在 `_token_guard` 存活期内有效。
        let first_res = unsafe {
            GetTokenInformation(token_handle, TokenUser, None, 0, &mut required_len)
        };
        if let Err(err) = first_res {
            if err.code() != ERROR_INSUFFICIENT_BUFFER.to_hresult() {
                return Err(io::Error::other(format!(
                    "获取 TokenUser 缓冲区长度失败: {err}"
                )));
            }
        }
        if required_len == 0 {
            return Err(io::Error::other("GetTokenInformation 返回空长度"));
        }

        let mut buffer = vec![0u8; required_len as usize];
        // SAFETY: `buffer` 已按 `required_len` 分配且独占可写，长度与传入参数严格匹配。
        unsafe {
            GetTokenInformation(
                token_handle,
                TokenUser,
                Some(buffer.as_mut_ptr() as *mut c_void),
                required_len,
                &mut required_len,
            )
            .map_err(|err| io::Error::other(format!("读取 TokenUser 失败: {err}")))?;
        }

        // SAFETY: `GetTokenInformation(..., TokenUser, ...)` 已成功将 `TOKEN_USER` 写入 `buffer`，在 `buffer` 存活期间只读解引用合法。
        let token_user = unsafe { &*(buffer.as_ptr() as *const TOKEN_USER) };
        let mut sid_pwstr = PWSTR::null();
        // SAFETY: `token_user.User.Sid` 位于有效的 `buffer` 内，`&mut sid_pwstr` 为有效输出指针；分配的内存立即交由 `LocalAllocGuard` 释放。
        unsafe {
            ConvertSidToStringSidW(token_user.User.Sid, &mut sid_pwstr)
                .map_err(|err| io::Error::other(format!("ConvertSidToStringSidW 失败: {err}")))?;
        }
        let _sid_guard = LocalAllocGuard(sid_pwstr.0 as *mut c_void);

        // SAFETY: `ConvertSidToStringSidW` 成功返回的 `sid_pwstr` 指向以 NUL 结尾的有效 UTF-16 字符串，且在 `_sid_guard` 释放前有效。
        unsafe {
            sid_pwstr
                .to_string()
                .map_err(|err| io::Error::other(format!("解析用户 SID 字符串失败: {err}")))
        }
    }

    fn create_pipe_server(
        pipe_name: &str,
        user_sid: &str,
        first_instance: bool,
    ) -> io::Result<NamedPipeServer> {
        // 仅允许当前用户完全访问，不继承句柄，并拒绝所有远程客户端。
        let sddl = format!("D:(A;;GA;;;{user_sid})\0");
        let sddl_wide: Vec<u16> = sddl.encode_utf16().collect();

        let mut sec_desc = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `sddl_wide` 为以 NUL 结尾的有效 UTF-16 切片，`&mut sec_desc` 为有效输出指针；分配的安全描述符立即交由 `LocalAllocGuard` 释放。
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR::from_raw(sddl_wide.as_ptr()),
                SDDL_REVISION_1,
                &mut sec_desc,
                None,
            )
            .map_err(|err| {
                io::Error::other(format!(
                    "ConvertStringSecurityDescriptorToSecurityDescriptorW 失败: {err}"
                ))
            })?;
        }
        let _sd_guard = LocalAllocGuard(sec_desc.0);

        let mut sec_attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sec_desc.0,
            bInheritHandle: false.into(),
        };

        let mut opts = ServerOptions::new();
        opts.first_pipe_instance(first_instance)
            .reject_remote_clients(true);

        // SAFETY: `&mut sec_attrs` 指向已初始化的 `SECURITY_ATTRIBUTES`，其 `lpSecurityDescriptor` 在 `_sd_guard` 存活期间保持有效，仅在同步创建管道期间借用。
        unsafe {
            opts.create_with_security_attributes_raw(
                pipe_name,
                (&mut sec_attrs as *mut SECURITY_ATTRIBUTES).cast::<c_void>(),
            )
        }
    }

    pub(super) struct WindowsIpcListener {
        pipe_name: String,
        user_sid: String,
        current: NamedPipeServer,
    }

    impl WindowsIpcListener {
        pub(super) fn bind(data_dir: &Path) -> io::Result<Self> {
            let user_sid = cached_current_user_sid()?;
            let pipe_name = format_pipe_name(&user_sid, &normalize_data_dir(data_dir));
            let current = create_pipe_server(&pipe_name, &user_sid, true)?;
            Ok(Self {
                pipe_name,
                user_sid,
                current,
            })
        }

        pub(super) async fn accept(&mut self) -> io::Result<IpcStream> {
            self.current.connect().await?;
            let next = create_pipe_server(&self.pipe_name, &self.user_sid, false)?;
            let connected = mem::replace(&mut self.current, next);
            Ok(IpcStream {
                inner: WindowsIpcStream::Server(connected),
            })
        }
    }

    pub(super) enum WindowsIpcStream {
        Server(NamedPipeServer),
        Client(NamedPipeClient),
    }

    impl AsyncRead for WindowsIpcStream {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            match self.get_mut() {
                Self::Server(server) => Pin::new(server).poll_read(cx, buf),
                Self::Client(client) => Pin::new(client).poll_read(cx, buf),
            }
        }
    }

    impl AsyncWrite for WindowsIpcStream {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            match self.get_mut() {
                Self::Server(server) => Pin::new(server).poll_write(cx, buf),
                Self::Client(client) => Pin::new(client).poll_write(cx, buf),
            }
        }

        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            match self.get_mut() {
                Self::Server(server) => Pin::new(server).poll_flush(cx),
                Self::Client(client) => Pin::new(client).poll_flush(cx),
            }
        }

        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            match self.get_mut() {
                Self::Server(server) => Pin::new(server).poll_shutdown(cx),
                Self::Client(client) => Pin::new(client).poll_shutdown(cx),
            }
        }
    }

    pub(super) async fn connect(data_dir: &Path) -> io::Result<IpcStream> {
        let pipe_name = daemon_pipe_name(data_dir);
        for attempt in 0..=PIPE_BUSY_MAX_RETRIES {
            match ClientOptions::new().open(&pipe_name) {
                Ok(client) => {
                    return Ok(IpcStream {
                        inner: WindowsIpcStream::Client(client),
                    });
                }
                Err(err)
                    if err.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32)
                        && attempt < PIPE_BUSY_MAX_RETRIES =>
                {
                    tokio::time::sleep(PIPE_BUSY_RETRY_DELAY).await;
                }
                Err(err) => return Err(err),
            }
        }

        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "连接 Windows IPC 命名管道多次遇到 ERROR_PIPE_BUSY",
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use serde::{Deserialize, Serialize};
    use tokio::io::AsyncWriteExt;

    use super::{IpcListener, IpcStream};
    use crate::ipc::framing::{read_frame, write_frame};

    /// 使用 `/tmp/xi-<8hex>` 短路径，避免触发 macOS `sun_path` 104 字节上限。
    struct ShortTempDir(PathBuf);

    impl ShortTempDir {
        fn new() -> Self {
            let id = uuid::Uuid::new_v4().simple().to_string();
            let dir = if cfg!(unix) {
                PathBuf::from(format!("/tmp/xi-{}", &id[..8]))
            } else {
                std::env::temp_dir().join(format!("xi-{}", &id[..8]))
            };
            std::fs::create_dir_all(&dir).expect("创建临时测试目录");
            Self(dir)
        }
    }

    impl Drop for ShortTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct EchoPayload {
        client_id: usize,
        seq: u32,
        body: String,
    }

    #[tokio::test]
    async fn concurrent_clients_roundtrip_and_cleanup() {
        let temp = ShortTempDir::new();
        let mut listener = IpcListener::bind(&temp.0).expect("绑定 IPC 监听器");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let socket_path = super::daemon_socket_path(&temp.0);
            let mode = std::fs::metadata(&socket_path)
                .expect("读取 socket 元数据")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "Unix socket 权限必须严格为 0o600");
        }

        let client_count = 6usize;
        let server_task = tokio::spawn(async move {
            let mut handlers = Vec::with_capacity(client_count);
            for _ in 0..client_count {
                let stream = listener.accept().await.expect("接受客户端连接");
                handlers.push(tokio::spawn(async move {
                    let (mut reader, mut writer) = stream.into_split();
                    while let Some(msg) = read_frame::<_, EchoPayload>(&mut reader)
                        .await
                        .expect("服务端读取帧")
                    {
                        write_frame(&mut writer, &msg).await.expect("服务端回写帧");
                    }
                }));
            }
            for handler in handlers {
                handler.await.expect("服务端连接任务完成");
            }
            // 在此释放监听器，触发 Drop 清理 socket 文件。
            drop(listener);
        });

        let mut client_tasks = Vec::with_capacity(client_count);
        for client_id in 0..client_count {
            let dir = temp.0.clone();
            client_tasks.push(tokio::spawn(async move {
                let stream = IpcStream::connect(&dir).await.expect("客户端连接");
                let (mut reader, mut writer) = stream.into_split();
                for seq in 0..3u32 {
                    let req = EchoPayload {
                        client_id,
                        seq,
                        body: format!("client-{client_id}-seq-{seq}"),
                    };
                    write_frame(&mut writer, &req).await.expect("客户端发送帧");
                    let resp: Option<EchoPayload> =
                        read_frame(&mut reader).await.expect("客户端读取回显");
                    assert_eq!(resp, Some(req));
                }
                writer.shutdown().await.expect("关闭客户端写端");
            }));
        }

        for task in client_tasks {
            task.await.expect("客户端任务完成");
        }
        server_task.await.expect("服务端任务完成");

        #[cfg(unix)]
        {
            let socket_path = super::daemon_socket_path(&temp.0);
            assert!(
                !socket_path.exists(),
                "IpcListener Drop 后应清理已绑定的 socket 文件"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_listener_replaces_stale_socket_file() {
        let temp = ShortTempDir::new();
        let socket_path = super::daemon_socket_path(&temp.0);

        // 先绑定一个普通 std UnixListener 并直接释放，模拟异常退出后残留的 socket 文件。
        let stale = std::os::unix::net::UnixListener::bind(&socket_path).expect("创建残留 socket");
        drop(stale);
        assert!(socket_path.exists(), "前置条件：残留 socket 文件应存在");

        let listener = IpcListener::bind(&temp.0).expect("绑定应自动清理残留 socket");
        assert!(socket_path.exists());
        drop(listener);
        assert!(!socket_path.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_long_data_dir_falls_back_to_short_deterministic_socket_path() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;

        let temp = ShortTempDir::new();
        // 短目录沿用 `<data_dir>/daemon.sock`。
        assert_eq!(super::daemon_socket_path(&temp.0), temp.0.join("daemon.sock"));

        // 构造超过 115 字节的深层目录，触发 `sun_path` 上限回退。
        let deep_dir = temp
            .0
            .join("very-long-application-support-segment-alpha-0123456789")
            .join("very-long-application-support-segment-beta-0123456789")
            .join("xiaomi-interconnect");
        assert!(
            deep_dir.join("daemon.sock").as_os_str().as_bytes().len() > 115,
            "测试目录应明显超过 macOS 104 字节 sun_path 上限"
        );

        let mut listener = IpcListener::bind(&deep_dir).expect("超长目录应自动回退至短路径并绑定成功");
        let resolved = super::daemon_socket_path(&deep_dir);
        assert!(
            resolved.as_os_str().as_bytes().len() < 96,
            "回退套接字路径长度应严格小于 96 字节: {}",
            resolved.display()
        );
        assert_eq!(resolved, super::daemon_socket_path(&deep_dir), "回退路径必须确定性可复现");
        let mode = std::fs::metadata(&resolved)
            .expect("读取回退 socket 元数据")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "回退 Unix socket 权限必须严格为 0o600");

        let server_task = tokio::spawn(async move {
            let stream = listener.accept().await.expect("接受客户端连接");
            let (mut reader, mut writer) = stream.into_split();
            let msg: EchoPayload = read_frame(&mut reader)
                .await
                .expect("服务端读取帧")
                .expect("应收到请求帧");
            write_frame(&mut writer, &msg).await.expect("服务端回写帧");
            drop(listener);
        });

        let stream = IpcStream::connect(&deep_dir)
            .await
            .expect("客户端经超长 data_dir 应连接到同一短路径");
        let (mut reader, mut writer) = stream.into_split();
        let req = EchoPayload {
            client_id: 99,
            seq: 1,
            body: "long-path-fallback".to_string(),
        };
        write_frame(&mut writer, &req).await.expect("客户端发送帧");
        let resp: Option<EchoPayload> = read_frame(&mut reader).await.expect("客户端读取回显");
        assert_eq!(resp, Some(req));
        writer.shutdown().await.expect("关闭写端");
        server_task.await.expect("服务端任务完成");

        assert!(
            !resolved.exists(),
            "IpcListener Drop 后应清理回退短路径上的 socket 文件"
        );
    }
}
