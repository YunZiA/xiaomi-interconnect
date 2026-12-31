//! 后台守护进程单实例锁、旧版本平滑升级探测与 Unix v1 兼容套接字绑定。

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::ipc::IpcClient;
use crate::ipc::protocol::{system_rpc, ClientRole};

const UPGRADE_POLL_INTERVAL: Duration = Duration::from_millis(50);
const UPGRADE_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

/// 启动探测结果：决定当前进程是退出交由已有后台处理，还是成为新的后台守护进程。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProbeOutcome {
    /// 已有同版本守护进程运行（并已按需转发激活指令），当前进程可直接退出。
    HandledByExisting,
    /// 检测到旧版单进程客户端仍在运行，需先退出旧版本后再启动新版后台守护进程。
    LegacyInstanceRunning,
    /// 当前进程应接管锁并启动为后台守护进程。
    BecomeDaemon,
}

/// 连上已有同版本守护进程后执行的动作。
pub(crate) enum ExistingAction<'a> {
    Silent,
    ActivateUi,
    OpenMiShareSend(&'a [PathBuf]),
}

/// 探测是否已有后台守护进程运行；同版本直接唤醒或转发指令，跨版本先优雅关闭旧后台再接管。
///
/// 若新版 IPC 未就绪，会继续只读探测旧版单实例入口，避免在旧版仍在运行时并行拉起新版后台。
pub(crate) fn try_connect_or_upgrade(data_dir: &Path, activate_ui: bool) -> ProbeOutcome {
    let action = if activate_ui {
        ExistingAction::ActivateUi
    } else {
        ExistingAction::Silent
    };
    try_connect_or_upgrade_with_action(data_dir, action)
}

/// 探测已有后台并将外部互传文件列表转发给同版本守护进程；跨版本先优雅退出旧后台再接管。
pub(crate) fn try_forward_mishare_send(data_dir: &Path, paths: &[PathBuf]) -> ProbeOutcome {
    try_connect_or_upgrade_with_action(data_dir, ExistingAction::OpenMiShareSend(paths))
}

pub(crate) fn try_connect_or_upgrade_with_action(
    data_dir: &Path,
    action: ExistingAction<'_>,
) -> ProbeOutcome {
    let activate_legacy = !matches!(action, ExistingAction::Silent);
    let Ok(ipc) = IpcClient::connect_blocking(data_dir, ClientRole::Launcher) else {
        if probe_legacy_instance(data_dir, activate_legacy) {
            return ProbeOutcome::LegacyInstanceRunning;
        }
        return ProbeOutcome::BecomeDaemon;
    };

    let local_build = crate::runtime::runtime_build_id();
    if ipc.server_build_id() == local_build {
        match action {
            ExistingAction::Silent => {}
            ExistingAction::ActivateUi => {
                let _ = ipc.call_blocking(system_rpc::ActivateUi);
            }
            ExistingAction::OpenMiShareSend(paths) => {
                if let Err(err) = ipc.call_blocking(system_rpc::OpenMiShareSend {
                    paths: paths.to_vec(),
                }) {
                    tracing::warn!(%err, "向已有守护进程转发互传文件失败，尝试回退唤醒主界面");
                    let _ = ipc.call_blocking(system_rpc::ActivateUi);
                }
            }
        }
        return ProbeOutcome::HandledByExisting;
    }

    tracing::info!(
        old_build = ipc.server_build_id(),
        new_build = local_build,
        old_pid = ipc.server_pid(),
        "检测到旧版本后台守护进程，请求优雅退出后接管"
    );
    let _ = ipc.call_blocking(system_rpc::SystemShutdown);
    drop(ipc);

    let deadline = Instant::now() + UPGRADE_WAIT_TIMEOUT;
    while Instant::now() < deadline {
        std::thread::sleep(UPGRADE_POLL_INTERVAL);
        if IpcClient::connect_blocking(data_dir, ClientRole::Launcher).is_ok() {
            continue;
        }
        if let Ok(Some(guard)) = try_acquire_daemon_lock(data_dir) {
            // 仅探测旧进程是否已释放互斥锁，立即归还以便后续主流程正式持锁。
            drop(guard);
            break;
        }
    }

    ProbeOutcome::BecomeDaemon
}

/// 探测旧版单进程客户端是否仍在运行；若存在则按需转发激活信号并提示用户先退出旧版。
fn probe_legacy_instance(data_dir: &Path, activate_ui: bool) -> bool {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::net::UnixStream;

        let sock_path = data_dir.join("ui.sock");
        let Ok(mut stream) = UnixStream::connect(&sock_path) else {
            return false;
        };
        if activate_ui {
            let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
            let _ = stream.write_all(b"activate\n");
            let _ = stream.flush();
        }
        tracing::warn!(
            socket = %sock_path.display(),
            "检测到旧版本小米互联实例仍在运行，请先退出旧版本后再启动新版后台守护进程"
        );
        true
    }

    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{
            EVENT_MODIFY_STATE, OpenEventW, OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE, SetEvent,
        };
        use windows::core::HSTRING;

        let _ = data_dir;
        let legacy_mutex = HSTRING::from("Local\\com.xiaomi.interconnect.ui");
        // 只读探测旧版命名互斥锁，避免抢占或创建旧版锁句柄。
        // SAFETY: `&legacy_mutex` 为有效以 NUL 结尾的 UTF-16 `HSTRING`，成功返回的句柄在下方立即关闭。
        let Ok(mutex) =
            (unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, &legacy_mutex) })
        else {
            return false;
        };
        // SAFETY: `mutex` 由上方 `OpenMutexW` 成功返回并独占，此处仅关闭一次。
        unsafe {
            let _ = CloseHandle(mutex);
        }
        if activate_ui {
            let activate_event = HSTRING::from("Local\\com.xiaomi.interconnect.activate");
            // SAFETY: `&activate_event` 为有效以 NUL 结尾的 UTF-16 `HSTRING`，成功返回的句柄在下方触发后立即关闭。
            if let Ok(event) = unsafe { OpenEventW(EVENT_MODIFY_STATE, false, &activate_event) } {
                // SAFETY: `event` 为本次 `OpenEventW` 成功返回的有效事件句柄，触发后仅关闭一次。
                unsafe {
                    let _ = SetEvent(event);
                    let _ = CloseHandle(event);
                }
            }
        }
        tracing::warn!(
            "检测到旧版本小米互联实例仍在运行，请先退出旧版本后再启动新版后台守护进程"
        );
        true
    }

    #[cfg(not(any(unix, target_os = "windows")))]
    {
        let _ = (data_dir, activate_ui);
        false
    }
}

/// 后台守护进程独占锁守卫；释放或进程异常退出时由操作系统自动回收。
pub(crate) struct DaemonLockGuard {
    #[cfg(unix)]
    _file: std::fs::File,
    #[cfg(target_os = "windows")]
    handle: windows::Win32::Foundation::HANDLE,
}

#[cfg(target_os = "windows")]
impl Drop for DaemonLockGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            // SAFETY: `self.handle` 由 `DaemonLockGuard` 独占所有权且已判非无效，仅在 `Drop` 中关闭一次。
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(self.handle);
            }
        }
    }
}

/// 规范化 Windows 数据目录路径并派生稳定的后台单实例互斥锁名称。
///
/// 统一处理路径分隔符、尾随反斜杠、大小写与 `\\?\` / `\\?\UNC\` 扩展前缀，
/// 配合调用前的 `create_dir_all` + `canonicalize`，确保并发首次启动得到一致锁名。
#[cfg(any(target_os = "windows", test))]
fn windows_daemon_mutex_name(canonical_dir: &Path) -> String {
    use sha2::{Digest, Sha256};

    let raw = canonical_dir.to_string_lossy().replace('/', "\\");
    let stripped = if let Some(rest) = raw
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| raw.strip_prefix(r"\\?\unc\"))
    {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw
    };
    let normalized = stripped.trim_end_matches('\\').to_ascii_lowercase();
    let digest = Sha256::digest(normalized.as_bytes());
    let suffix = hex::encode(&digest[..8]);
    format!("Local\\com.xiaomi.interconnect.daemon.{suffix}")
}

/// 尝试以非阻塞方式获取指定 `data_dir` 的后台守护进程单实例锁。
///
/// 返回 `Ok(None)` 表示已有另一守护进程持有锁。
pub(crate) fn try_acquire_daemon_lock(data_dir: &Path) -> io::Result<Option<DaemonLockGuard>> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;

        std::fs::create_dir_all(data_dir)?;
        let lock_path = data_dir.join("daemon.lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;

        // SAFETY: `file` 在当前作用域有效，传入其有效文件描述符执行非阻塞排他文件锁 `flock`。
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(Some(DaemonLockGuard { _file: file }));
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::WouldBlock {
            return Ok(None);
        }
        Err(err)
    }

    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
        use windows::Win32::System::Threading::CreateMutexW;
        use windows::core::HSTRING;

        // 先确保目录存在再规范化，避免首次并发启动一方走原始路径、另一方走 canonicalize 扩展路径。
        std::fs::create_dir_all(data_dir)?;
        let canonical = std::fs::canonicalize(data_dir)?;
        let mutex_name = windows_daemon_mutex_name(&canonical);

        // SAFETY: 互斥锁名称为有效 UTF-16 `HSTRING`；成功返回的句柄若已存在则立即关闭，否则交由 `DaemonLockGuard` RAII 管理。
        let handle = unsafe { CreateMutexW(None, true, &HSTRING::from(mutex_name)) }
            .map_err(|err| io::Error::other(format!("创建 Windows 后台单实例互斥锁失败: {err}")))?;
        // SAFETY: `GetLastError` 紧跟 `CreateMutexW` 在同一线程查询线程局部错误码，无指针依赖。
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            // SAFETY: `handle` 为本次 `CreateMutexW` 打开的已有互斥锁句柄，此处仅关闭一次。
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Ok(None);
        }
        Ok(Some(DaemonLockGuard { handle }))
    }

    #[cfg(not(any(unix, target_os = "windows")))]
    {
        let _ = data_dir;
        Ok(Some(DaemonLockGuard {}))
    }
}

/// Unix v1 兼容套接字路径守卫，在守护进程退出时清理 `ui.sock`。
#[cfg(unix)]
pub(crate) struct UiCompatSocketGuard {
    path: std::path::PathBuf,
}

#[cfg(unix)]
impl Drop for UiCompatSocketGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// 绑定 Unix v1 兼容套接字 `<data_dir>/ui.sock`（权限 `0o600`，非阻塞）。
///
/// 绑定前先探测是否已有存活监听者；若存活则拒绝删除并放弃绑定，避免破坏旧版或其他正在运行的实例。
#[cfg(unix)]
pub(crate) fn bind_compat_ui_socket(
    data_dir: &Path,
) -> Option<(std::os::unix::net::UnixListener, UiCompatSocketGuard)> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};

    let sock_path = data_dir.join("ui.sock");
    if let Some(parent) = sock_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if UnixStream::connect(&sock_path).is_ok() {
        tracing::warn!(
            socket = %sock_path.display(),
            "兼容套接字 ui.sock 仍有存活监听者，跳过覆盖绑定以免破坏现有实例"
        );
        return None;
    }
    let _ = std::fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).ok()?;
    std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600)).ok()?;
    listener.set_nonblocking(true).ok()?;
    Some((listener, UiCompatSocketGuard { path: sock_path }))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;
    use std::sync::mpsc;

    fn make_temp_dir(prefix: &str) -> PathBuf {
        let hex = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let dir = PathBuf::from(format!("/tmp/{prefix}-{hex}"));
        std::fs::create_dir_all(&dir).expect("创建单实例测试临时目录");
        dir
    }

    #[test]
    fn try_connect_or_upgrade_detects_live_legacy_ui_sock_and_forwards_activate() {
        let dir = make_temp_dir("xi-si-leg");
        let sock_path = dir.join("ui.sock");
        let listener = UnixListener::bind(&sock_path).expect("绑定模拟旧版 ui.sock");

        let (tx, rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().expect("接收旧版 ui.sock 连接");
                let mut buf = Vec::new();
                let _ = stream.read_to_end(&mut buf);
                let _ = tx.send(buf);
            }
        });

        assert_eq!(
            try_connect_or_upgrade(&dir, true),
            ProbeOutcome::LegacyInstanceRunning
        );
        let first = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("应收到转发的 activate 指令");
        assert_eq!(first, b"activate\n");

        assert_eq!(
            try_connect_or_upgrade(&dir, false),
            ProbeOutcome::LegacyInstanceRunning
        );
        let second = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("静默探测也应命中旧版监听");
        assert!(second.is_empty());

        server.join().expect("等待模拟旧版监听线程退出");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bind_compat_ui_socket_refuses_to_unlink_live_ui_sock() {
        let dir = make_temp_dir("xi-si-live");
        let sock_path = dir.join("ui.sock");
        let _live_listener = UnixListener::bind(&sock_path).expect("绑定存活 ui.sock");

        assert!(bind_compat_ui_socket(&dir).is_none());
        assert!(sock_path.exists());
        assert!(
            UnixStream::connect(&sock_path).is_ok(),
            "存活 ui.sock 不得被解除链接"
        );

        drop(_live_listener);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bind_compat_ui_socket_cleans_up_stale_ui_sock() {
        let dir = make_temp_dir("xi-si-stale");
        let sock_path = dir.join("ui.sock");
        {
            let _stale_listener = UnixListener::bind(&sock_path).expect("创建陈旧 ui.sock");
        }
        assert!(sock_path.exists());
        assert!(UnixStream::connect(&sock_path).is_err());

        let bound = bind_compat_ui_socket(&dir);
        assert!(bound.is_some(), "陈旧 ui.sock 应被清理并重新绑定");
        assert!(UnixStream::connect(&sock_path).is_ok());

        drop(bound);
        assert!(!sock_path.exists(), "守卫释放后应清理 ui.sock");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn try_acquire_daemon_lock_creates_missing_dir_and_blocks_second_holder() {
        let hex = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let dir = PathBuf::from(format!("/tmp/xi-si-newdir-{hex}"));
        assert!(!dir.exists());

        let first = try_acquire_daemon_lock(&dir)
            .expect("首次获取后台锁不应报错")
            .expect("首次应成功持锁");
        assert!(dir.is_dir(), "获取锁前应先创建数据目录");

        let second = try_acquire_daemon_lock(&dir).expect("二次探测后台锁不应报错");
        assert!(second.is_none(), "已有持锁实例时二次获取必须返回 None");

        drop(first);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod windows_mutex_tests {
    use super::windows_daemon_mutex_name;
    use std::path::Path;

    #[test]
    fn windows_daemon_mutex_name_normalizes_extended_prefix_slashes_and_case() {
        let plain = windows_daemon_mutex_name(Path::new(
            r"C:\Users\Demo\AppData\Local\XiaomiInterconnect",
        ));
        let extended = windows_daemon_mutex_name(Path::new(
            r"\\?\C:\Users\Demo\AppData\Local\XiaomiInterconnect\",
        ));
        let forward_lower = windows_daemon_mutex_name(Path::new(
            "c:/users/demo/appdata/local/xiaomiinterconnect/",
        ));
        assert_eq!(plain, extended);
        assert_eq!(plain, forward_lower);

        let unc_plain = windows_daemon_mutex_name(Path::new(r"\\server\share\XiaomiInterconnect"));
        let unc_extended =
            windows_daemon_mutex_name(Path::new(r"\\?\UNC\server\share\XiaomiInterconnect\"));
        assert_eq!(unc_plain, unc_extended);
    }
}
