//! 后台守护进程子进程监管器。
//!
//! 负责按需拉起或唤醒独立 `--ui` 主界面进程，以单一所有权追踪弹窗等辅助子进程及其退出清理回调，
//! 并在守护进程退出时立即拒绝待决令牌、广播优雅关闭与超时回收。

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::host::lock_policy::LatchMutex;
use crate::ipc::IpcServer;

/// 冷启动宽限窗口：子进程刚拉起尚未连上 IPC 时不重复 spawn。
const UI_SPAWN_GRACE: Duration = Duration::from_secs(5);
const SHUTDOWN_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(25);
const EXTRA_REAP_POLL_INTERVAL: Duration = Duration::from_millis(50);

struct ManagedChild {
    child: Child,
    on_exit: Option<Box<dyn FnOnce() + Send + 'static>>,
}

/// 守护进程子进程监管器。
pub(crate) struct ChildSupervisor {
    ui_child: Arc<LatchMutex<Option<(Child, Instant)>>>,
    extra_children: Arc<LatchMutex<HashMap<u64, ManagedChild>>>,
    next_extra_id: AtomicU64,
    reaper_running: Arc<AtomicBool>,
    shutdown_requested: AtomicBool,
    ipc_server: Arc<IpcServer>,
    data_dir: PathBuf,
    custom_data_dir: Option<PathBuf>,
    ui_spawn_grace: Duration,
}

impl ChildSupervisor {
    pub(crate) fn new(
        ipc_server: Arc<IpcServer>,
        data_dir: PathBuf,
        custom_data_dir: Option<PathBuf>,
    ) -> Arc<Self> {
        Arc::new(Self {
            ui_child: Arc::new(LatchMutex::new(None)),
            extra_children: Arc::new(LatchMutex::new(HashMap::new())),
            next_extra_id: AtomicU64::new(1),
            reaper_running: Arc::new(AtomicBool::new(false)),
            shutdown_requested: AtomicBool::new(false),
            ipc_server,
            data_dir,
            custom_data_dir,
            ui_spawn_grace: UI_SPAWN_GRACE,
        })
    }

    fn spawn_reaper_thread(&self) {
        let ui_child = Arc::clone(&self.ui_child);
        let extra_children = Arc::clone(&self.extra_children);
        let running = Arc::clone(&self.reaper_running);
        if std::thread::Builder::new()
            .name("daemon-child-reaper".into())
            .stack_size(256 * 1024)
            .spawn(move || run_child_reaper(ui_child, extra_children, running))
            .is_err()
        {
            self.reaper_running.store(false, Ordering::Release);
            tracing::warn!("无法创建守护进程子进程回收线程");
        }
    }

    /// 协调单个 `--ui` 槽位状态：
    /// - 返回 `true` 表示已转发激活或仍在冷启动宽限期内，无需拉起新进程；
    /// - 返回 `false` 表示槽位已安全清空（若存在超时未连上 IPC 的旧进程，已先终止并回收），允许拉起新进程。
    fn reclaim_or_wait_ui_slot(&self, slot: &mut Option<(Child, Instant)>) -> bool {
        // 1. 先清理已经退出的旧 `--ui` 子进程句柄，避免僵尸进程残留。
        if let Some((child, _)) = slot.as_mut() {
            match child.try_wait() {
                Ok(None) => {}
                Ok(Some(_)) | Err(_) => {
                    *slot = None;
                }
            }
        }

        // 2. 子进程仍在运行且已连上 IPC：直接置前唤醒。
        if let Some((child, started_at)) = slot.as_ref() {
            if self.ipc_server.has_ui_client() {
                #[cfg(target_os = "windows")]
                // SAFETY: `child.id()` 为已存活子进程的合法 PID，`AllowSetForegroundWindow` 无指针参数且允许跨线程调用。
                unsafe {
                    let _ = windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(
                        child.id(),
                    );
                }
                let _ = child.id();
                self.ipc_server.broadcast_activate_window();
                return true;
            }
            // 3. 刚拉起宽限期内正在冷启动连接 IPC，跳过重复拉起。
            if started_at.elapsed() < self.ui_spawn_grace {
                return true;
            }
            // 4. 超过宽限期仍未连接 IPC：必须先终止并回收旧子进程，避免失去监管产生双窗口或僵尸进程。
            if let Some((mut stale_child, started_at)) = slot.take() {
                tracing::warn!(
                    pid = stale_child.id(),
                    elapsed_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX),
                    "上次拉起的 --ui 子进程超时未连接 IPC，终止并回收旧进程后重新拉起"
                );
                let _ = stale_child.kill();
                let _ = stale_child.wait();
            }
            return false;
        } else if self.ipc_server.has_ui_client() {
            // 兼容外部手动启动并接入 IPC 的 `--ui` 进程。
            self.ipc_server.broadcast_activate_window();
            return true;
        }

        false
    }

    /// 激活已运行的 `--ui` 界面进程；若当前无界面进程则按需拉起一个新进程。
    pub(crate) fn activate_or_spawn_ui(&self) {
        if self.shutdown_requested.load(Ordering::Acquire) {
            return;
        }
        let should_spawn_reaper = self.ui_child.with(|slot| {
            if self.reclaim_or_wait_ui_slot(slot) {
                return false;
            }
            if self.shutdown_requested.load(Ordering::Acquire) {
                return false;
            }

            // 4. 拉起新的独立 `--ui` 子进程，并透传自定义 `--data-dir`。
            let exe = match std::env::current_exe() {
                Ok(exe) => exe,
                Err(err) => {
                    tracing::warn!(%err, "无法解析当前可执行文件路径，跳过拉起 --ui 子进程");
                    return false;
                }
            };

            let mut cmd = Command::new(exe);
            cmd.arg("--ui");
            if let Some(custom_dir) = self.custom_data_dir.as_deref() {
                cmd.arg("--data-dir").arg(custom_dir);
            }
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());

            match cmd.spawn() {
                Ok(child) => {
                    tracing::info!(
                        pid = child.id(),
                        data_dir = %self.data_dir.display(),
                        "已拉起独立 --ui 主界面子进程"
                    );
                    *slot = Some((child, Instant::now()));
                    !self.reaper_running.swap(true, Ordering::AcqRel)
                }
                Err(err) => {
                    tracing::warn!(%err, "拉起 --ui 子进程失败");
                    false
                }
            }
        });
        if should_spawn_reaper {
            self.spawn_reaper_thread();
        }
    }

    /// 返回监管器所属的数据目录路径。
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) fn data_dir(&self) -> &std::path::Path {
        &self.data_dir
    }

    /// 若当前有正在运行的 `--ui` 主界面进程，则仅优雅关闭它（不影响后台与其他弹窗子进程）并返回 `true`。
    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    fn stop_running_ui_for_restart(&self) -> bool {
        if self.shutdown_requested.load(Ordering::Acquire) {
            return false;
        }
        let mut tracked = self.ui_child.with(|slot| {
            if let Some((child, _)) = slot.as_mut() {
                if !matches!(child.try_wait(), Ok(None)) {
                    *slot = None;
                }
            }
            slot.take().map(|(child, _)| child)
        });
        let had_ipc_ui = self.ipc_server.has_ui_client();
        if tracked.is_none() && !had_ipc_ui {
            return false;
        }

        self.ipc_server.broadcast_ui_shutdown();

        let deadline = Instant::now() + SHUTDOWN_WAIT_TIMEOUT;
        while Instant::now() < deadline {
            if let Some(child) = tracked.as_mut() {
                if !matches!(child.try_wait(), Ok(None)) {
                    tracked = None;
                }
            }
            if tracked.is_none() && !self.ipc_server.has_ui_client() {
                break;
            }
            std::thread::sleep(SHUTDOWN_POLL_INTERVAL);
        }

        if let Some(mut child) = tracked {
            let _ = child.kill();
            let _ = child.wait();
        }

        !self.shutdown_requested.load(Ordering::Acquire)
    }

    /// 仅在主界面当前处于运行状态时重启 `--ui` 子进程以应用新的图形渲染偏好；不影响后台守护进程与辅助弹窗。
    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    pub(crate) fn restart_ui_if_running(&self) -> bool {
        if !self.stop_running_ui_for_restart() {
            return false;
        }
        self.activate_or_spawn_ui();
        true
    }

    /// 以单一所有权登记辅助子进程及其退出清理回调；有受监管子进程时由唯一轻量轮询线程负责回收，全部为空即自动退出。
    pub(crate) fn track_child_with_cleanup(
        &self,
        child: Child,
        on_exit: Box<dyn FnOnce() + Send + 'static>,
    ) {
        let result = self.extra_children.with(|table| {
            if self.shutdown_requested.load(Ordering::Acquire) {
                return Err((child, on_exit));
            }
            let id = self.next_extra_id.fetch_add(1, Ordering::Relaxed);
            table.insert(
                id,
                ManagedChild {
                    child,
                    on_exit: Some(on_exit),
                },
            );
            Ok(!self.reaper_running.swap(true, Ordering::AcqRel))
        });

        match result {
            Ok(true) => self.spawn_reaper_thread(),
            Ok(false) => {}
            Err((mut child, on_exit)) => {
                let _ = child.kill();
                let _ = child.wait();
                on_exit();
            }
        }
    }

    /// 立即拒绝待决互传令牌、广播退出并等待全部受监管子进程在宽限期内优雅结束，超时后强制终止并回收。
    pub(crate) fn shutdown_all_children(&self) {
        self.shutdown_requested.store(true, Ordering::Release);
        self.ipc_server.cancel_all_prompts();
        self.ipc_server.broadcast_shutdown();

        let mut children = Vec::new();
        let mut pending_cleanups = Vec::new();
        if let Some((child, _)) = self.ui_child.with(|slot| slot.take()) {
            children.push(child);
        }
        self.extra_children.with(|extra| {
            for (_, mut entry) in extra.drain() {
                if let Some(on_exit) = entry.on_exit.take() {
                    pending_cleanups.push(on_exit);
                }
                children.push(entry.child);
            }
        });

        for cleanup in pending_cleanups {
            cleanup();
        }

        if children.is_empty() {
            return;
        }

        let deadline = Instant::now() + SHUTDOWN_WAIT_TIMEOUT;
        while Instant::now() < deadline {
            children.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
            if children.is_empty() {
                return;
            }
            std::thread::sleep(SHUTDOWN_POLL_INTERVAL);
        }

        for mut child in children {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// 统一回收 `--ui` 主界面子进程与辅助子进程；仅在两者均为空时自动退出。
fn run_child_reaper(
    ui_child: Arc<LatchMutex<Option<(Child, Instant)>>>,
    extra_children: Arc<LatchMutex<HashMap<u64, ManagedChild>>>,
    running: Arc<AtomicBool>,
) {
    loop {
        let mut exited_callbacks = Vec::new();
        // 固定加锁顺序：先 `ui_child` 后 `extra_children`，杜绝死锁与丢失唤醒竞态。
        let should_exit = ui_child.with(|ui_slot| {
            if let Some((child, _)) = ui_slot.as_mut() {
                if !matches!(child.try_wait(), Ok(None)) {
                    *ui_slot = None;
                }
            }

            extra_children.with(|guard| {
                let mut finished_ids = Vec::new();
                for (&id, entry) in guard.iter_mut() {
                    if !matches!(entry.child.try_wait(), Ok(None)) {
                        finished_ids.push(id);
                    }
                }
                for id in finished_ids {
                    if let Some(mut entry) = guard.remove(&id) {
                        if let Some(on_exit) = entry.on_exit.take() {
                            exited_callbacks.push(on_exit);
                        }
                    }
                }
                if ui_slot.is_none() && guard.is_empty() {
                    // 在同时持有两把锁的状态下清除活跃标记，避免与新登记子进程产生丢失唤醒竞态。
                    running.store(false, Ordering::Release);
                    true
                } else {
                    false
                }
            })
        });

        for cb in exited_callbacks {
            cb();
        }

        if should_exit {
            break;
        }
        std::thread::sleep(EXTRA_REAP_POLL_INTERVAL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::Runtime;
    use std::sync::mpsc;

    fn test_supervisor() -> (PathBuf, Arc<IpcServer>, Arc<ChildSupervisor>) {
        let hex = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let dir = PathBuf::from(format!("/tmp/xi-sup-{hex}"));
        std::fs::create_dir_all(&dir).expect("创建监管器测试临时目录");
        let runtime = Runtime::open_for_test(&dir).expect("打开测试运行时");
        let server = IpcServer::start(runtime, Arc::new(|| {}), Arc::new(|| {}))
            .expect("启动测试 IpcServer");
        let supervisor = ChildSupervisor::new(Arc::clone(&server), dir.clone(), None);
        (dir, server, supervisor)
    }

    fn spawn_short_lived_child() -> Child {
        #[cfg(unix)]
        {
            Command::new("/bin/sh")
                .args(["-c", "exit 0"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("拉起短生命周期测试子进程")
        }
        #[cfg(windows)]
        {
            Command::new("cmd")
                .args(["/C", "exit 0"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("拉起短生命周期测试子进程")
        }
    }

    fn spawn_long_running_child() -> Child {
        #[cfg(unix)]
        {
            Command::new("/bin/sh")
                .args(["-c", "sleep 30"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("拉起长生命周期测试子进程")
        }
        #[cfg(windows)]
        {
            Command::new("cmd")
                .args(["/C", "ping -n 30 127.0.0.1 >nul"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("拉起长生命周期测试子进程")
        }
    }

    #[test]
    fn track_child_with_cleanup_invokes_on_exit_when_child_exits_normally() {
        let (dir, server, supervisor) = test_supervisor();
        let (tx, rx) = mpsc::channel();
        supervisor.track_child_with_cleanup(
            spawn_short_lived_child(),
            Box::new(move || {
                let _ = tx.send(());
            }),
        );
        rx.recv_timeout(Duration::from_secs(2))
            .expect("子进程正常退出后应及时触发 on_exit 回调");
        server.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shutdown_all_children_terminates_running_child_and_invokes_on_exit() {
        let (dir, server, supervisor) = test_supervisor();
        let (tx, rx) = mpsc::channel();
        supervisor.track_child_with_cleanup(
            spawn_long_running_child(),
            Box::new(move || {
                let _ = tx.send(());
            }),
        );
        supervisor.shutdown_all_children();
        rx.recv_timeout(Duration::from_secs(1))
            .expect("shutdown_all_children 应触发仍在运行子进程的 on_exit 回调");
        server.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exited_ui_child_is_reaped_automatically_without_reactivation() {
        let (dir, server, supervisor) = test_supervisor();
        let should_spawn = supervisor.ui_child.with(|slot| {
            *slot = Some((spawn_short_lived_child(), Instant::now()));
            !supervisor.reaper_running.swap(true, Ordering::AcqRel)
        });
        if should_spawn {
            supervisor.spawn_reaper_thread();
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let ui_empty = supervisor.ui_child.with(|slot| slot.is_none());
            if ui_empty && !supervisor.reaper_running.load(Ordering::Acquire) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        assert!(
            supervisor.ui_child.with(|slot| slot.is_none()),
            "短生命周期 ui_child 退出后应由回收线程自动清理，无需再次调用 activate_or_spawn_ui"
        );
        assert!(
            !supervisor.reaper_running.load(Ordering::Acquire),
            "所有子进程均为空后回收线程应自动退出"
        );
        server.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_ui_child_past_grace_is_terminated_and_reaped_before_respawn() {
        let (dir, server, supervisor) = test_supervisor();
        let child = spawn_long_running_child();
        let pid = child.id();
        let mut slot = Some((child, Instant::now()));

        // 宽限期内：保留原进程继续等待其连接 IPC，不终止也不允许重复拉起。
        assert!(supervisor.reclaim_or_wait_ui_slot(&mut slot));
        assert!(slot.is_some());

        // 超过宽限期仍未连接 IPC：必须先终止并回收旧进程，清空槽位后再允许拉起替代进程。
        if let Some((_, started_at)) = slot.as_mut() {
            *started_at = Instant::now() - supervisor.ui_spawn_grace - Duration::from_secs(1);
        }
        assert!(!supervisor.reclaim_or_wait_ui_slot(&mut slot));
        assert!(slot.is_none());

        #[cfg(unix)]
        {
            // SAFETY: 信号 0 仅探测指定 PID 是否存在，不向进程发送任何信号。
            let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
            assert_eq!(rc, -1, "超时被替换的旧 --ui 子进程应已终止且不留僵尸");
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ESRCH),
                "旧 --ui 子进程 PID 应已被彻底回收"
            );
        }
        #[cfg(not(unix))]
        let _ = pid;

        server.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_running_ui_for_restart_returns_false_when_no_ui_is_running() {
        let (dir, server, supervisor) = test_supervisor();
        assert!(!supervisor.stop_running_ui_for_restart());
        assert!(!supervisor.restart_ui_if_running());
        server.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_running_ui_for_restart_terminates_ui_child_without_touching_extra_children() {
        let (dir, server, supervisor) = test_supervisor();
        let ui_child = spawn_long_running_child();
        let ui_pid = ui_child.id();
        supervisor.ui_child.with(|slot| {
            *slot = Some((ui_child, Instant::now()));
        });

        let extra_exited = Arc::new(AtomicBool::new(false));
        let extra_exited_flag = Arc::clone(&extra_exited);
        supervisor.track_child_with_cleanup(
            spawn_long_running_child(),
            Box::new(move || {
                extra_exited_flag.store(true, Ordering::Release);
            }),
        );

        assert!(supervisor.stop_running_ui_for_restart());
        assert!(supervisor.ui_child.with(|slot| slot.is_none()));
        assert!(
            !extra_exited.load(Ordering::Acquire),
            "重启 --ui 不得误杀其他辅助子进程"
        );

        #[cfg(unix)]
        {
            // SAFETY: 信号 0 仅探测指定 PID 是否存在，不向进程发送任何信号。
            let rc = unsafe { libc::kill(ui_pid as libc::pid_t, 0) };
            assert_eq!(rc, -1, "重启前旧 --ui 子进程应已终止并回收");
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ESRCH)
            );
        }
        #[cfg(not(unix))]
        let _ = ui_pid;

        supervisor.shutdown_all_children();
        assert!(extra_exited.load(Ordering::Acquire));
        server.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn broadcast_ui_shutdown_only_notifies_ui_clients_and_preserves_confirm_clients() {
        let (dir, server, _supervisor) = test_supervisor();
        let ui_client = crate::ipc::IpcClient::connect(&dir, crate::ipc::protocol::ClientRole::Ui)
            .await
            .expect("连接 UI IPC 客户端");
        let confirm_client =
            crate::ipc::IpcClient::connect(&dir, crate::ipc::protocol::ClientRole::ConfirmWindow)
                .await
                .expect("连接 ConfirmWindow IPC 客户端");

        assert!(server.broadcast_ui_shutdown());

        tokio::time::timeout(Duration::from_secs(1), ui_client.wait_shutdown())
            .await
            .expect("UI 客户端应收到定向退出通知");

        let confirm_got_shutdown =
            tokio::time::timeout(Duration::from_millis(150), confirm_client.wait_shutdown())
                .await
                .is_ok();
        assert!(
            !confirm_got_shutdown,
            "定向关闭 --ui 不得向互传确认弹窗客户端广播 Shutdown"
        );

        server.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
